#![cfg(unix)]

use dim_acp::{AcpGateway, Io};
use dim_client::{Client, ConnectionConfig, DaemonProfile, Server};
use rutis::host::CtxHost;
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::oneshot,
};

async fn read_frame(reader: &mut (impl AsyncBufReadExt + Unpin)) -> Option<Value> {
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    (read > 0).then(|| serde_json::from_str(&line).unwrap())
}

async fn frame(reader: &mut (impl AsyncBufReadExt + Unpin)) -> Value {
    read_frame(reader).await.expect("the peer stays open")
}

async fn reply(reader: &mut (impl AsyncBufReadExt + Unpin), id: u64) -> Value {
    loop {
        let frame = frame(reader).await;
        if frame["id"] == json!(id) {
            return frame;
        }
    }
}

async fn send(writer: &mut (impl AsyncWriteExt + Unpin), value: Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
    writer.flush().await.unwrap();
}

#[tokio::test]
async fn a_gateway_call_without_a_line_targets_the_default_branch() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (submitted, submit_seen) = oneshot::channel();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.submit","session.stop","session.branches","session.methods","session.input.pending","session.question.pending","session.turn.get","session.exec.pending"]}})).await;
        let mut submitted = Some(submitted);
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let branch = request["params"]["branchId"]
                .as_str()
                .unwrap_or("main")
                .to_owned();
            let through = request["params"]["through"].as_u64().unwrap_or(2);
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    assert_eq!(request["params"]["expectedCwd"], json!(daemon_cwd));
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "sequence":2,"cwd":daemon_cwd,
                        "model":{"providerId":"fixture","modelId":"fixture-model"}}}),
                    )
                    .await;
                }
                "session.branches" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{
                        "defaultBranchId":"line-1",
                        "branches":[
                            {"branchId":"main","state":"open","head":2},
                            {"branchId":"line-1","parentBranchId":"main","branchPoint":1,"state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    let cut = request["params"]["through"].as_u64().unwrap_or(2);
                    if branch == "main" {
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{
                            "events":[],"through":cut,"nextBefore":null,"nextAfter":cut}}),
                        )
                        .await;
                    } else {
                        assert_eq!(branch, "line-1", "the recovery reads the default branch");
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{
                            "events":[],"through":2,"nextBefore":null,"nextAfter":2}}),
                        )
                        .await;
                    }
                }
                "session.methods" => {
                    let methods: Vec<_> = [
                        "session.input.pending",
                        "session.question.pending",
                        "session.exec.pending",
                        "session.turn.get",
                    ]
                    .into_iter()
                    .map(|name| json!({"name":name,"mutating":false}))
                    .collect();
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"methods":methods}}),
                    )
                    .await;
                }
                "session.question.pending" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "branchId":branch,"through":through,"batches":[],"next":null}}),
                    )
                    .await;
                }
                "session.exec.pending" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "branchId":branch,"through":through,"tasks":[],"next":null}}),
                    )
                    .await;
                }
                "session.input.pending" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "branchId":branch,"through":through,"inputs":[],"next":null}}),
                    )
                    .await;
                }
                "session.turn.get" => {
                    assert_eq!(branch, "line-1", "the turn read is the default branch's");
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "branchId":branch,"through":through,"turn":null,"output":null}}),
                    )
                    .await;
                }
                "session.submit" => {
                    assert_eq!(
                        request["params"]["branchId"],
                        json!("line-1"),
                        "a prompt with no line reaches the Session's default branch"
                    );
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"event":{
                        "id":"in-1","sequence":3,"create_at":1,"type":"input","name":"message",
                        "data":{"user":{"content":[{"type":"text","text":"hello"}]},"mode":"queue"}}}})).await;
                    submitted.take().unwrap().send(()).unwrap();
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    let initialize = reply(&mut read, 1).await;
    assert!(initialize["error"].is_null(), "{initialize}");
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    let loaded = reply(&mut read, 2).await;
    assert!(loaded["error"].is_null(), "{loaded}");
    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"session","prompt":[{"type":"text","text":"hello"}]}})).await;
    tokio::time::timeout(Duration::from_secs(5), submit_seen)
        .await
        .unwrap()
        .unwrap();
    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

fn maybe_option<'a>(value: &'a Value, id: &str) -> Option<&'a Value> {
    value
        .pointer("/result/configOptions")
        .or_else(|| value.pointer("/params/update/configOptions"))
        .and_then(Value::as_array)
        .expect("config options")
        .iter()
        .find(|option| option["id"] == json!(id))
}

fn option<'a>(value: &'a Value, id: &str) -> &'a Value {
    maybe_option(value, id).expect("the named option")
}

fn option_values(option: &Value) -> Vec<&str> {
    option["options"]
        .as_array()
        .expect("select options")
        .iter()
        .map(|choice| choice["value"].as_str().expect("choice value"))
        .collect()
}

fn capability_snapshot(provider_id: &str, model_id: &str, reasoning: Value) -> Value {
    let mut capabilities = dim_agent_types::ModelCapabilities::with_limits(64_000, 2_048);
    capabilities.reasoning = !reasoning.is_null();
    let mut snapshot = json!({
        "target": {"providerId": provider_id, "modelId": model_id},
        "capabilities": capabilities,
    });
    if !reasoning.is_null() {
        snapshot["reasoning"] = reasoning;
    }
    snapshot
}

async fn config_update(reader: &mut (impl AsyncBufReadExt + Unpin)) -> Value {
    loop {
        let frame = frame(reader).await;
        if frame["params"]["update"]["sessionUpdate"] == json!("config_option_update") {
            return frame;
        }
    }
}

#[tokio::test]
async fn a_gateway_load_folds_the_default_branchs_cursor() {
    for (line, cursor, listed_line) in [
        ("main", 2, "main"),
        ("line-1", 5, "line-1"),
        ("line-1", 5, "main"),
    ] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = home.path().join("daemon.sock");
        let cwd = home.path().to_str().unwrap().to_owned();
        let listener = UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let daemon_cwd = cwd.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = frame(&mut read).await;
            send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.exec.pending","session.history","session.history.latestTurn","session.input.pending","session.input_lookup","session.methods","session.model.get","session.model.update","session.question.pending","session.stop","session.submit","session.summaries","session.turn.get","provider.models.query"]}})).await;
            let mut listed = 0;
            while let Some(request) = read_frame(&mut read).await {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let branch = request["params"]["branchId"]
                    .as_str()
                    .unwrap_or(line)
                    .to_owned();
                let through = request["params"]["through"].as_u64().unwrap_or(cursor);
                let id = request["id"].clone();
                match method.as_str() {
                    "session.attach" => {
                        assert_eq!(request["params"]["expectedCwd"], json!(daemon_cwd));
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"A"},"defaultBranch":{"branchId":line,"sequence":cursor}}})).await;
                    }
                    "session.branches" => {
                        let mut branches = vec![json!({"branchId":"main","state":"open","head":2})];
                        if line != "main" {
                            branches.push(json!({"branchId":line,"parentBranchId":"main","branchPoint":1,"state":"open","head":2}));
                        }
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":listed_line,"branches":branches}})).await;
                    }
                    "session.history" => {
                        if branch != line {
                            let cut = request["params"]["through"].as_u64().unwrap_or(1);
                            send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":cut,"nextBefore":null,"nextAfter":cut}})).await;
                            continue;
                        }
                        assert_eq!(branch, line, "the recovery reads the default branch");
                        assert!(
                            request["params"].get("before").is_none(),
                            "a line's configuration is not paged out of its history"
                        );
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":cursor,"nextBefore":1,"nextAfter":cursor}})).await;
                    }
                    "session.model.get" => {
                        assert_eq!(branch, line, "a line's configuration is its own");
                        assert_eq!(through, cursor, "read at the line's own cursor");
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":line,"through":cursor,"configuration":{"model":{"providerId":"fixture","modelId":"B"}}}})).await;
                    }
                    "provider.models.query" => {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"models":[{"providerId":"fixture","model":{"id":"A","name":"A"}},{"providerId":"fixture","model":{"id":"B","name":"B"}}],"next":null}})).await;
                    }
                    "session.summaries" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[]})).await;
                        if listed == 0 {
                            listed = 1;
                            let sequence = cursor + 1;
                            send(&mut write,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":line,"event":{"id":format!("configured-{sequence}"),"sequence":sequence,"create_at":1,"type":"context","name":"configured","data":{"timeline":line,"revision":"r1","provider_id":"fixture","model_id":"B"}}}})).await;
                        }
                    }
                    "session.methods" => {
                        let methods: Vec<_> = [
                            "session.input.pending",
                            "session.question.pending",
                            "session.exec.pending",
                            "session.turn.get",
                        ]
                        .into_iter()
                        .map(|name| json!({"name":name,"mutating":false}))
                        .collect();
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"methods":methods}}),
                        )
                        .await;
                    }
                    "session.exec.pending" => {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"tasks":[],"next":null}})).await;
                    }
                    "session.input.pending" => {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"inputs":[],"next":null}})).await;
                    }
                    "session.question.pending" => {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"batches":[],"next":null}})).await;
                    }
                    "session.turn.get" => {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"turn":null,"output":null}})).await;
                    }
                    "session.detach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                        break;
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        });
        let client = Client::connect(&ConnectionConfig {
            endpoint,
            server: Server {
                program: "unused".into(),
                embedded: false,
            },
            profile: Some(DaemonProfile::Product),
            client_kind: "other",
            client_name: "AcpGateway",
            protocol_version: 3,
        })
        .await
        .unwrap();
        let (peer, transport) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let (gateway, finished) = AcpGateway::new(
            client,
            Io {
                reader: Box::new(reader),
                writer: Box::new(writer),
            },
            None,
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        let root = rutis::Ctx::root().unwrap();
        let mounted = root.plugin(gateway);
        (&mounted).await.unwrap();
        let (read, mut write) = tokio::io::split(peer);
        let mut read = BufReader::new(read);
        send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
        let initialize = reply(&mut read, 1).await;
        assert!(initialize["error"].is_null(), "{initialize}");
        send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
        let loaded = reply(&mut read, 2).await;
        assert!(loaded["error"].is_null(), "{loaded}");
        assert_eq!(
            option(&loaded, "model")["currentValue"],
            json!(if line == "main" { "A" } else { "B" }),
            "the load shows the model of the line its cursor names"
        );
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"session/list","params":{}}),
        )
        .await;
        let update = config_update(&mut read).await;
        assert_eq!(
            option(&update, "model")["currentValue"],
            json!("B"),
            "a fact after the cursor reaches the options: {update}"
        );
        drop(read);
        let _ = write.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
        mounted.dispose().await.unwrap();
        root.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_gateway_line_reads_its_model_when_display_omits_the_configuration() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.exec.pending","session.history","session.history.display","session.history.detail","session.history.display.tail","session.history.display.transcript","session.history.latestTurn","session.input.pending","session.input_lookup","session.methods","session.model.get","session.model.update","session.question.pending","session.stop","session.submit","session.summaries","session.turn.get","provider.models.query"]}})).await;
        let mut attachments = 0;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    attachments += 1;
                    let (sequence, model) = if attachments == 1 { (5, "A") } else { (6, "C") };
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":model},"defaultBranch":{"branchId":"line-1","sequence":sequence}}})).await;
                }
                "session.branches" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"line-1","branches":[{"branchId":"main","state":"open","head":2},{"branchId":"line-1","parentBranchId":"main","branchPoint":1,"state":"open","head":5}]}})).await;
                }
                "session.history.display" => {
                    let cut = request["params"]["through"].as_u64().unwrap_or(5);
                    if request["params"]["branchId"] != json!("line-1") {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"items":[],"through":cut,"nextBefore":null,"nextAfter":cut,"done":true}})).await;
                    } else {
                        assert_eq!(request["params"]["branchId"], json!("line-1"));
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"items":[],"through":5,"nextBefore":1,"nextAfter":5,"done":true}})).await;
                    }
                }
                "session.model.get" => {
                    assert_eq!(request["params"]["branchId"], json!("line-1"));
                    let through = request["params"]["through"].as_u64().unwrap_or(6);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"line-1","through":through,"configuration":{"model":{"providerId":"fixture","modelId":"B"}}}})).await;
                }
                "session.methods" => {
                    let methods: Vec<_> = [
                        "session.input.pending",
                        "session.question.pending",
                        "session.exec.pending",
                        "session.turn.get",
                        "session.model.update",
                    ]
                    .into_iter()
                    .map(|name| json!({"name":name,"mutating":name == "session.model.update"}))
                    .collect();
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"methods":methods}}),
                    )
                    .await;
                }
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                        {"providerId":"fixture","model":{"id":"A","name":"A"}},
                        {"providerId":"fixture","model":{"id":"B","name":"B"}},
                        {"providerId":"fixture","model":{"id":"C","name":"C"}}],"next":null}}),
                    )
                    .await;
                }
                "session.model.update" => {
                    assert_eq!(request["params"]["branchId"], json!("line-1"));
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"Configuration was superseded by another update","data":{"appError":"configuration_superseded"}}})).await;
                }
                "session.summaries" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[]})).await;
                }
                "session.question.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"batches":[],"next":null}})).await;
                }
                "session.input.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"inputs":[],"next":null}})).await;
                }
                "session.exec.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"tasks":[],"next":null}})).await;
                }
                "session.turn.get" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"turn":null,"output":null}})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    let initialize = reply(&mut read, 1).await;
    assert!(initialize["error"].is_null(), "{initialize}");
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    let loaded = reply(&mut read, 2).await;
    assert!(loaded["error"].is_null(), "{loaded}");
    assert_eq!(
        option(&loaded, "model")["currentValue"],
        json!("B"),
        "the load shows the model `session.model.get` adopted for the line, not the reply's root model"
    );
    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"A"}})).await;
    let refused = reply(&mut read, 3).await;
    assert_eq!(
        refused["error"]["data"]["nativeAppError"],
        json!("configuration_superseded"),
        "{refused}"
    );
    let update = config_update(&mut read).await;
    assert_eq!(
        option(&update, "model")["currentValue"],
        json!("B"),
        "the refresh keeps the line's own model instead of reseeding the reply's root model: {update}"
    );
    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn a_gateway_refresh_keeps_its_cutoff_against_a_delayed_configuration() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.exec.pending","session.history","session.history.display","session.history.detail","session.history.display.tail","session.history.display.transcript","session.history.latestTurn","session.input.pending","session.input_lookup","session.list","session.methods","session.model.get","session.model.update","session.question.pending","session.stop","session.submit","session.summaries","session.turn.get","provider.models.query"]}})).await;
        let mut attachments = 0;
        let mut delayed = false;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    attachments += 1;
                    let (sequence, model) = if attachments == 1 { (5, "A") } else { (6, "C") };
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":model},"defaultBranch":{"branchId":"line-1","sequence":sequence}}})).await;
                }
                "session.branches" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"line-1","branches":[{"branchId":"main","state":"open","head":2},{"branchId":"line-1","parentBranchId":"main","branchPoint":1,"state":"open","head":7}]}})).await;
                }
                "session.history.display" => {
                    let cut = request["params"]["through"].as_u64().unwrap_or(5);
                    if request["params"]["branchId"] != json!("line-1") {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"items":[],"through":cut,"nextBefore":null,"nextAfter":cut,"done":true}})).await;
                    } else {
                        assert_eq!(request["params"]["branchId"], json!("line-1"));
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"items":[],"through":5,"nextBefore":1,"nextAfter":5,"done":true}})).await;
                    }
                }
                "session.model.get" => {
                    assert_eq!(request["params"]["branchId"], json!("line-1"));
                    let through = request["params"]["through"].as_u64().unwrap_or(7);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"line-1","through":through,"configuration":{"model":{"providerId":"fixture","modelId":"B"}}}})).await;
                }
                "session.methods" => {
                    let methods: Vec<_> = [
                        "session.input.pending",
                        "session.question.pending",
                        "session.exec.pending",
                        "session.turn.get",
                        "session.model.update",
                    ]
                    .into_iter()
                    .map(|name| json!({"name":name,"mutating":name == "session.model.update"}))
                    .collect();
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"methods":methods}}),
                    )
                    .await;
                }
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                        {"providerId":"fixture","model":{"id":"A","name":"A"}},
                        {"providerId":"fixture","model":{"id":"B","name":"B"}},
                        {"providerId":"fixture","model":{"id":"C","name":"C"}}],"next":null}}),
                    )
                    .await;
                }
                "session.model.update" => {
                    assert_eq!(request["params"]["branchId"], json!("line-1"));
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"Configuration was superseded by another update","data":{"appError":"configuration_superseded"}}})).await;
                }
                "session.summaries" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[]})).await;
                    if !delayed {
                        delayed = true;
                        send(&mut write,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":"line-1","event":{"id":"configured-6","sequence":6,"create_at":1,"type":"context","name":"configured","data":{"timeline":"line-1","revision":"revision-1","provider_id":"fixture","model_id":"A"}}}})).await;
                    }
                }
                "session.question.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"batches":[],"next":null}})).await;
                }
                "session.input.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"inputs":[],"next":null}})).await;
                }
                "session.exec.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"tasks":[],"next":null}})).await;
                }
                "session.turn.get" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].as_u64().unwrap_or(5);
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"turn":null,"output":null}})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    let initialize = reply(&mut read, 1).await;
    assert!(initialize["error"].is_null(), "{initialize}");
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    let loaded = reply(&mut read, 2).await;
    assert!(loaded["error"].is_null(), "{loaded}");
    assert_eq!(
        option(&loaded, "model")["currentValue"],
        json!("B"),
        "the load shows the model `session.model.get` adopted for the line"
    );
    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"A"}})).await;
    let refused = reply(&mut read, 3).await;
    assert_eq!(
        refused["error"]["data"]["nativeAppError"],
        json!("configuration_superseded"),
        "{refused}"
    );
    let refreshed = config_update(&mut read).await;
    assert_eq!(
        option(&refreshed, "model")["currentValue"],
        json!("B"),
        "the refresh reads the line's current configuration: {refreshed}"
    );
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":4,"method":"session/list","params":{}}),
    )
    .await;
    let delayed = config_update(&mut read).await;
    assert_eq!(
        option(&delayed, "model")["currentValue"],
        json!("B"),
        "a configuration older than the refresh's cutoff must not replace its model: {delayed}"
    );
    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

async fn serve_recovery(
    read: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    write: &mut tokio::net::unix::OwnedWriteHalf,
    line: &str,
    cursor: u64,
) {
    while let Some(request) = read_frame(read).await {
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        let branch = request["params"]["branchId"]
            .as_str()
            .unwrap_or(line)
            .to_owned();
        let through = request["params"]["through"].as_u64().unwrap_or(cursor);
        let id = request["id"].clone();
        match method.as_str() {
            "session.attach" => {
                send(
                    write,
                    json!({"jsonrpc":"2.0","id":id,"result":{
                    "sequence":cursor,"model":{"providerId":"fixture","modelId":"A"},
                    "defaultBranch":{"branchId":line,"sequence":cursor}}}),
                )
                .await;
            }
            "session.branches" => {
                let mut branches = vec![json!({"branchId":"main","state":"open","head":cursor})];
                if line != "main" {
                    branches.push(json!({"branchId":line,"parentBranchId":"main","branchPoint":1,"state":"open","head":cursor}));
                }
                send(
                    write,
                    json!({"jsonrpc":"2.0","id":id,"result":{
                    "defaultBranchId":line,"branches":branches}}),
                )
                .await;
            }
            "session.history" => {
                let through = request["params"]["through"].as_u64().unwrap_or(cursor);
                send(
                    write,
                    json!({"jsonrpc":"2.0","id":id,"result":{
                    "events":[],"through":through,"nextBefore":null,"nextAfter":through}}),
                )
                .await;
            }
            "session.methods" => {
                let methods: Vec<_> = [
                    "session.input.pending",
                    "session.question.pending",
                    "session.exec.pending",
                    "session.turn.get",
                ]
                .into_iter()
                .map(|name| json!({"name":name,"mutating":false}))
                .collect();
                send(
                    write,
                    json!({"jsonrpc":"2.0","id":id,"result":{"methods":methods}}),
                )
                .await;
            }
            "session.exec.pending" | "session.input.pending" | "session.question.pending" => {
                let key = if method == "session.exec.pending" {
                    "tasks"
                } else if method == "session.input.pending" {
                    "inputs"
                } else {
                    "batches"
                };
                send(
                    write,
                    json!({"jsonrpc":"2.0","id":id,"result":{
                    "branchId":branch,"through":through,key:[],"next":null}}),
                )
                .await;
            }
            "session.turn.get" => {
                if request["params"]
                    .as_object()
                    .is_some_and(|params| params.contains_key("inputId"))
                {
                    send(
                        write,
                        json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32000,"message":"fixture: the input is not on this line",
                        "data":{"appError":"input_not_on_line"}}}),
                    )
                    .await;
                    continue;
                }
                send(
                    write,
                    json!({"jsonrpc":"2.0","id":id,"result":{
                    "branchId":branch,"through":through,"turn":null,"output":null}}),
                )
                .await;
            }
            "session.detach" => {
                send(write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                break;
            }
            other => panic!("unexpected {other}: {request}"),
        }
    }
}

#[tokio::test]
async fn a_recovery_settles_the_prompt_the_moved_default_left_behind() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.attach","session.attach.expectedCwd","session.create","session.branches","session.detach","session.exec.pending","session.history","session.history.latestTurn","session.input.pending","session.input_lookup","session.methods","session.model.update","session.question.pending","session.stop","session.submit","session.summaries","session.turn.get","session.turn.get.inputId"]}})).await;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            if method == "session.submit" {
                assert_eq!(request["params"]["branchId"], json!("main"));
                let submission = request["params"]["submissionId"].clone();
                send(
                    &mut write,
                    json!({"jsonrpc":"2.0","id":id,"result":{"event":{
                    "id":"in-1","sequence":3,"create_at":1,"type":"input","name":"message",
                    "data":{"user":{"content":[{"type":"text","text":"hello"}]},"mode":"queue"}}}}),
                )
                .await;
                send(&mut write,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":"main","event":{"id":"in-1","sequence":3,"create_at":1,"type":"input","name":"message","data":{"submission_id":submission,"user":{"content":[{"type":"text","text":"hello"}]},"mode":"queue"}}}})).await;
                break;
            }
            match method.as_str() {
                "session.attach" => {
                    assert_eq!(request["params"]["expectedCwd"], json!(daemon_cwd));
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{
                        "sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"A"},
                        "defaultBranch":{"branchId":"main","sequence":2}}})).await;
                }
                "session.branches" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "defaultBranchId":"main",
                        "branches":[{"branchId":"main","state":"open","head":2}]}}),
                    )
                    .await;
                }
                "session.history" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "events":[],"through":2,"nextBefore":null,"nextAfter":2}}),
                    )
                    .await;
                }
                "session.methods" => {
                    let methods: Vec<_> = [
                        "session.input.pending",
                        "session.question.pending",
                        "session.exec.pending",
                        "session.turn.get",
                    ]
                    .into_iter()
                    .map(|name| json!({"name":name,"mutating":false}))
                    .collect();
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"methods":methods}}),
                    )
                    .await;
                }
                "session.input_lookup" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"status":"unknown"}}),
                    )
                    .await;
                }
                "session.exec.pending" | "session.input.pending" | "session.question.pending" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].clone();
                    let key = if method == "session.exec.pending" {
                        "tasks"
                    } else if method == "session.input.pending" {
                        "inputs"
                    } else {
                        "batches"
                    };
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "branchId":branch,"through":through,key:[],"next":null}}),
                    )
                    .await;
                }
                "session.turn.get" => {
                    let branch = request["params"]["branchId"].clone();
                    let through = request["params"]["through"].clone();
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{
                        "branchId":branch,"through":through,"turn":null,"output":null}}),
                    )
                    .await;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
        drop(write);
        drop(read);
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.attach","session.attach.expectedCwd","session.create","session.branches","session.detach","session.exec.pending","session.history","session.history.latestTurn","session.input.pending","session.input_lookup","session.methods","session.model.update","session.question.pending","session.stop","session.submit","session.summaries","session.turn.get","session.turn.get.inputId"]}})).await;
        serve_recovery(&mut read, &mut write, "line-1", 5).await;
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    let initialize = reply(&mut read, 1).await;
    assert!(initialize["error"].is_null(), "{initialize}");
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    let loaded = reply(&mut read, 2).await;
    assert!(loaded["error"].is_null(), "{loaded}");
    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"session","prompt":[{"type":"text","text":"hello"}]}})).await;
    let settled = reply(&mut read, 3).await;
    assert_eq!(
        settled["error"]["data"]["code"],
        json!("submission_unknown"),
        "the moved default settles the prompt instead of reading another line: {settled}"
    );
    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn a_gateway_load_keeps_the_default_line_apart_from_the_root() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.attach","session.attach.expectedCwd","session.attach.expectedConfig","session.branches","session.create","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let mut attached = false;
        let mut updated = false;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let branch = request["params"]["branchId"]
                .as_str()
                .unwrap_or("line-1")
                .to_owned();
            let through = request["params"]["through"].as_u64().unwrap_or(5);
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    assert_eq!(request["params"]["expectedCwd"], json!(daemon_cwd));
                    assert_eq!(
                        request["params"]["expectedConfig"],
                        json!({"modelId":"B"}),
                        "the load hands the request's expectation to the attach"
                    );
                    attached = true;
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"root-route","modelId":"A"},"catalogProviderId":"root-catalog","defaultBranch":{"branchId":"line-1","sequence":5}}})).await;
                }
                "session.branches" => {
                    assert!(
                        attached,
                        "the checked attach passes before the directory is read"
                    );
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"line-1","branches":[{"branchId":"main","state":"open","head":2},{"branchId":"line-1","parentBranchId":"main","branchPoint":1,"state":"open","head":5}]}})).await;
                }
                "session.history" => {
                    if branch != "line-1" {
                        let cut = request["params"]["through"].as_u64().unwrap_or(1);
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":cut,"nextBefore":null,"nextAfter":cut}})).await;
                    } else {
                        assert_eq!(branch, "line-1", "the recovery reads the default line");
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":5,"nextBefore":null,"nextAfter":5}})).await;
                    }
                }
                "session.methods" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "provider.models.query" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"models":[{"providerId":"fixture","model":{"id":"A","name":"A"}},{"providerId":"fixture","model":{"id":"B","name":"B"}},{"providerId":"fixture","model":{"id":"C","name":"C"}}],"next":null}})).await;
                }
                "session.model.get" => {
                    assert_eq!(branch, "line-1", "the line's configuration is its own");
                    if updated {
                        assert!(
                            request["params"].get("through").is_none(),
                            "post-update refresh reads latest adopted configuration"
                        );
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"line-1","through":6,"configuration":{"model":{"providerId":"route-1","modelId":"C"},"catalogProviderId":"fixture"}}})).await;
                    } else {
                        assert_eq!(through, 5, "read at the line's own cursor");
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"line-1","through":5,"configuration":{"model":{"providerId":"fixture","modelId":"B"}}}})).await;
                    }
                }
                "session.model.update" => {
                    assert_eq!(branch, "line-1", "the config write stays on the line");
                    assert_eq!(request["params"]["providerId"], json!("fixture"));
                    assert_eq!(request["params"]["modelId"], json!("C"));
                    updated = true;
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"route-1","modelId":"C"},"outcome":"adopted"}})).await;
                }
                "session.turn.get" => {
                    assert_eq!(branch, "line-1", "the turn read is the default line's");
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":branch,"through":through,"turn":null,"output":null}})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    let initialize = reply(&mut read, 1).await;
    assert!(initialize["error"].is_null(), "{initialize}");
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"modelId":"B","configOptionValues":{}}}}}})).await;
    let loaded = reply(&mut read, 2).await;
    assert!(loaded["error"].is_null(), "{loaded}");
    assert_eq!(
        option(&loaded, "model")["currentValue"],
        json!("B"),
        "the load shows the default line's model, not the attach reply's root model: {loaded}"
    );
    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"C"}})).await;
    let configured = reply(&mut read, 3).await;
    assert!(configured["error"].is_null(), "{configured}");
    assert_eq!(
        option(&configured, "model")["currentValue"],
        json!("C"),
        "the adopted model keeps the catalog provider its line chose: {configured}"
    );
    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_negotiates_entry_range_history_and_falls_back_without_entries_feature() {
    use dim_client::window::{
        EARLIER_ENTRIES, EARLIER_ENTRIES_LIMIT, INITIAL_ENTRIES, INITIAL_ENTRIES_LIMIT,
    };
    use std::sync::Arc;

    for advertise_entries in [true, false] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let cwd = home.path().to_str().unwrap().to_owned();
        let endpoint = home.path().join("daemon.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let daemon_cwd = cwd.clone();
        let recorded = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let recorded_server = recorded.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = frame(&mut read).await;
            let mut features = vec![
                "session.create",
                "session.attach",
                "session.attach.expectedCwd",
                "session.branches",
                "session.detach",
                "session.exec.pending",
                "session.history",
                "session.history.display",
                "session.history.detail",
                "session.history.display.tail",
                "session.history.display.transcript",
                "session.history.latestTurn",
                "session.input.pending",
                "session.input_lookup",
                "session.methods",
                "session.model.get",
                "session.model.update",
                "session.question.pending",
                "session.stop",
                "session.submit",
                "session.summaries",
                "session.turn.get",
                "provider.models.query",
            ];
            if advertise_entries {
                features.push("session.history.display.entries");
            }
            send(
                &mut write,
                json!({
                    "jsonrpc": "2.0", "id": hello["id"],
                    "result": {
                        "instanceId": "fixture", "serverVersion": "fixture",
                        "protocolVersion": 3, "daemonProfile": {"kind": "product"},
                        "features": features
                    }
                }),
            )
            .await;
            while let Some(request) = read_frame(&mut read).await {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let id = request["id"].clone();
                match method.as_str() {
                    "session.attach" => {
                        send(
                            &mut write,
                            json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {
                                    "sequence": 10, "cwd": daemon_cwd,
                                    "model": {"providerId": "fixture", "modelId": "A"}
                                }
                            }),
                        )
                        .await;
                    }
                    "session.branches" => {
                        send(
                            &mut write,
                            json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {
                                    "defaultBranchId": "main",
                                    "branches": [{"branchId": "main", "state": "open", "head": 10}]
                                }
                            }),
                        )
                        .await;
                    }
                    "session.history.display" => {
                        recorded_server.lock().await.push(request["params"].clone());
                        let before = request["params"].get("before").and_then(Value::as_u64);
                        let reply = if before.is_none() {
                            json!({
                                "items": [{
                                    "id": "e10", "sequence": 10, "create_at": 10,
                                    "type": "input", "name": "message",
                                    "data": {"user": {"content": [{"type": "text", "text": "hi"}]}}
                                }],
                                "through": 10, "nextBefore": 10, "nextAfter": 10, "done": false
                            })
                        } else {
                            json!({
                                "items": [{
                                    "id": "e1", "sequence": 1, "create_at": 1,
                                    "type": "input", "name": "message",
                                    "data": {"user": {"content": [{"type": "text", "text": "old"}]}}
                                }],
                                "through": 10, "nextBefore": 1, "nextAfter": 10, "done": true
                            })
                        };
                        send(
                            &mut write,
                            json!({"jsonrpc": "2.0", "id": id, "result": reply}),
                        )
                        .await;
                    }
                    "session.methods" => {
                        send(
                            &mut write,
                            json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {"methods": [
                                    {"name": "session.input.pending", "mutating": false},
                                    {"name": "session.question.pending", "mutating": false},
                                    {"name": "session.exec.pending", "mutating": false},
                                    {"name": "session.turn.get", "mutating": false}
                                ]}
                            }),
                        )
                        .await;
                    }
                    "provider.models.query" => {
                        send(
                            &mut write,
                            json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {"models": [{"providerId": "fixture", "model": {"id": "A", "name": "A"}}], "next": null}
                            }),
                        )
                        .await;
                    }
                    "session.question.pending" => {
                        send(
                            &mut write,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"branchId": "main", "through": 10, "batches": [], "next": null}}),
                        )
                        .await;
                    }
                    "session.input.pending" => {
                        send(
                            &mut write,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"branchId": "main", "through": 10, "inputs": [], "next": null}}),
                        )
                        .await;
                    }
                    "session.exec.pending" => {
                        send(
                            &mut write,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"branchId": "main", "through": 10, "tasks": [], "next": null}}),
                        )
                        .await;
                    }
                    "session.turn.get" => {
                        send(
                            &mut write,
                            json!({"jsonrpc": "2.0", "id": id, "result": {"branchId": "main", "through": 10, "turn": null, "output": null}}),
                        )
                        .await;
                    }
                    "session.detach" => {
                        send(
                            &mut write,
                            json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                        )
                        .await;
                        break;
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        });
        let client = Client::connect(&ConnectionConfig {
            endpoint,
            server: Server {
                program: "unused".into(),
                embedded: false,
            },
            profile: Some(DaemonProfile::Product),
            client_kind: "other",
            client_name: "AcpGateway",
            protocol_version: 3,
        })
        .await
        .unwrap();
        let (peer, transport) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let (gateway, finished) = AcpGateway::new(
            client,
            Io {
                reader: Box::new(reader),
                writer: Box::new(writer),
            },
            None,
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        let root = rutis::Ctx::root().unwrap();
        let mounted = root.plugin(gateway);
        (&mounted).await.unwrap();
        let (read, mut write) = tokio::io::split(peer);
        let mut read = BufReader::new(read);
        send(
            &mut write,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1, "clientCapabilities": {}}}),
        )
        .await;
        assert!(reply(&mut read, 1).await["error"].is_null());
        send(
            &mut write,
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/load", "params": {"sessionId": "session", "cwd": cwd, "mcpServers": []}}),
        )
        .await;
        let loaded = reply(&mut read, 2).await;
        assert!(loaded["error"].is_null(), "{loaded}");
        send(
            &mut write,
            json!({"jsonrpc": "2.0", "id": 3, "method": "_lody/session/history/read", "params": {"sessionId": "session", "version": 2, "before": 10, "through": 10}}),
        )
        .await;
        let history = reply(&mut read, 3).await;
        assert!(history["error"].is_null(), "{history}");

        let requests = recorded.lock().await;
        assert_eq!(requests.len(), 2, "{requests:?}");
        if advertise_entries {
            assert_eq!(requests[0]["tail"], true);
            assert_eq!(requests[0]["transcript"], true);
            assert_eq!(requests[0]["entries"], INITIAL_ENTRIES);
            assert_eq!(requests[0]["limit"], INITIAL_ENTRIES_LIMIT);
            assert_eq!(requests[1]["tail"], true);
            assert_eq!(requests[1]["transcript"], true);
            assert_eq!(requests[1]["entries"], EARLIER_ENTRIES);
            assert_eq!(requests[1]["limit"], EARLIER_ENTRIES_LIMIT);
            assert_eq!(requests[1]["before"], 10);
        } else {
            assert_eq!(requests[0]["tail"], true);
            assert_eq!(requests[0]["transcript"], true);
            assert!(requests[0].get("entries").is_none());
            assert_eq!(requests[0]["limit"], 32);
            assert_eq!(requests[1]["tail"], true);
            assert_eq!(requests[1]["transcript"], true);
            assert!(requests[1].get("entries").is_none());
            assert_eq!(requests[1]["limit"], 64);
        }
        drop(requests);
        drop(read);
        let _ = write.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
        mounted.dispose().await.unwrap();
        root.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn setting_unchanged_model_keeps_effort_option_in_reply_and_update() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let snapshot_a = capability_snapshot(
            "fixture",
            "A",
            json!({"supported":true,"effortOptions":["low","medium","high"]}),
        );
        let mut effort = "high".to_owned();
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot_a,"modelPreferences":{"reasoningEffort":effort}}})).await;
                }
                "session.branches" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                }
                "session.methods" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "provider.models.query" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"models":[{"providerId":"fixture","model":{"id":"A","name":"A"}}],"next":null}})).await;
                }
                "session.turn.get" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                }
                "session.model.update" => {
                    if let Some(next_effort) =
                        request["params"]["modelPreferences"]["reasoningEffort"].as_str()
                    {
                        effort = next_effort.to_owned();
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"A"},"outcome":"adopted"}})).await;
                    } else {
                        assert_eq!(request["params"]["modelId"], json!("A"));
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"A"},"outcome":"unchanged"}})).await;
                    }
                }
                "session.model.get" => {
                    assert_eq!(
                        effort, "low",
                        "unchanged model with snapshot skips model.get"
                    );
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":3,"configuration":{"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot_a,"modelPreferences":{"reasoningEffort":effort}}}})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    assert!(reply(&mut read, 1).await["error"].is_null());
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    let loaded = reply(&mut read, 2).await;
    assert_eq!(option(&loaded, "model")["currentValue"], json!("A"));
    assert_eq!(option(&loaded, "effort")["currentValue"], json!("high"));

    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"A"}})).await;
    let unchanged = reply(&mut read, 3).await;
    assert!(unchanged["error"].is_null(), "{unchanged}");
    assert_eq!(option(&unchanged, "model")["currentValue"], json!("A"));
    let effort_reply = option(&unchanged, "effort");
    assert_eq!(effort_reply["category"], json!("thought_level"));
    assert_eq!(effort_reply["currentValue"], json!("high"));
    assert_eq!(
        option_values(effort_reply),
        ["provider-default", "low", "medium", "high"]
    );
    let update = config_update(&mut read).await;
    assert_eq!(option(&update, "model")["currentValue"], json!("A"));
    let effort_update = option(&update, "effort");
    assert_eq!(effort_update["currentValue"], json!("high"));
    assert_eq!(
        option_values(effort_update),
        ["provider-default", "low", "medium", "high"]
    );

    send(&mut write,json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"session","configId":"effort","value":"low"}})).await;
    let lowered = reply(&mut read, 4).await;
    assert!(lowered["error"].is_null(), "{lowered}");
    assert_eq!(option(&lowered, "effort")["currentValue"], json!("low"));
    let lowered_update = config_update(&mut read).await;
    assert_eq!(
        option(&lowered_update, "effort")["currentValue"],
        json!("low")
    );

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn switching_models_refreshes_and_clears_effort_in_reply_and_update() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let snapshot_a = capability_snapshot(
            "fixture",
            "A",
            json!({"supported":true,"effortOptions":["low","high"]}),
        );
        let snapshot_b = capability_snapshot(
            "fixture",
            "B",
            json!({"supported":true,"effortOptions":["minimal","medium","max"]}),
        );
        let snapshot_c = capability_snapshot("fixture", "C", Value::Null);
        let mut current = "A".to_owned();
        let mut sequence = 2u64;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot_a,"modelPreferences":{"reasoningEffort":"high"}}})).await;
                }
                "session.branches" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                }
                "session.methods" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "provider.models.query" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"models":[{"providerId":"fixture","model":{"id":"A","name":"A"}},{"providerId":"fixture","model":{"id":"B","name":"B"}},{"providerId":"fixture","model":{"id":"C","name":"C"}}],"next":null}})).await;
                }
                "session.turn.get" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                }
                "session.model.update" => {
                    let target = request["params"]["modelId"].as_str().unwrap().to_owned();
                    current = target.clone();
                    sequence += 1;
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":target},"outcome":"adopted"}})).await;
                }
                "session.model.get" => {
                    assert!(request["params"].get("through").is_none());
                    let snapshot = match current.as_str() {
                        "B" => &snapshot_b,
                        "C" => &snapshot_c,
                        _ => &snapshot_a,
                    };
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":sequence,"configuration":{"model":{"providerId":"fixture","modelId":current},"capabilitySnapshot":snapshot,"modelPreferences":{}}}})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    assert!(reply(&mut read, 1).await["error"].is_null());
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    let loaded = reply(&mut read, 2).await;
    assert_eq!(option(&loaded, "effort")["currentValue"], json!("high"));

    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"B"}})).await;
    let switched_b = reply(&mut read, 3).await;
    assert!(switched_b["error"].is_null(), "{switched_b}");
    assert_eq!(option(&switched_b, "model")["currentValue"], json!("B"));
    let effort_b = option(&switched_b, "effort");
    assert_eq!(effort_b["category"], json!("thought_level"));
    assert_eq!(effort_b["currentValue"], json!("provider-default"));
    assert_eq!(
        option_values(effort_b),
        ["provider-default", "minimal", "medium", "max"]
    );
    let update_b = config_update(&mut read).await;
    assert_eq!(option(&update_b, "model")["currentValue"], json!("B"));
    let effort_update_b = option(&update_b, "effort");
    assert_eq!(effort_update_b["currentValue"], json!("provider-default"));
    assert_eq!(
        option_values(effort_update_b),
        ["provider-default", "minimal", "medium", "max"]
    );

    send(&mut write,json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"C"}})).await;
    let switched_c = reply(&mut read, 4).await;
    assert!(switched_c["error"].is_null(), "{switched_c}");
    assert_eq!(option(&switched_c, "model")["currentValue"], json!("C"));
    assert!(
        maybe_option(&switched_c, "effort").is_none(),
        "model without reasoning effort omits effort in reply: {switched_c}"
    );
    let update_c = config_update(&mut read).await;
    assert_eq!(option(&update_c, "model")["currentValue"], json!("C"));
    assert!(
        maybe_option(&update_c, "effort").is_none(),
        "model without reasoning effort omits effort in update: {update_c}"
    );

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn concurrent_permission_and_configuration_events_do_not_clobber_model_update() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.methods","session.model.get","session.model.update","session.permission.get","session.permission.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let snapshot_a = capability_snapshot(
            "fixture",
            "A",
            json!({"supported":true,"effortOptions":["low","high"]}),
        );
        let snapshot_b = capability_snapshot(
            "fixture",
            "B",
            json!({"supported":true,"effortOptions":["minimal","max"]}),
        );
        let mut updates = 0u64;
        let mut emit_newer_on_catalog = false;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "session.attach" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot_a,"modelPreferences":{"reasoningEffort":"high"}}})).await;
                }
                "session.branches" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                }
                "session.methods" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true},{"name":"session.permission.get","mutating":false},{"name":"session.permission.update","mutating":true}]}})).await;
                }
                "session.permission.get" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"version":1,"policy":{"preset":"read-only"}}})).await;
                }
                "provider.models.query" => {
                    if emit_newer_on_catalog {
                        emit_newer_on_catalog = false;
                        send(&mut write,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":"main","event":{"id":"configured-6","sequence":6,"create_at":1,"type":"context","name":"configured","data":{"timeline":"main","revision":"r6","provider_id":"fixture","model_id":"B","capability_snapshot":snapshot_b,"model_preferences":{"reasoningEffort":"minimal"}}}}})).await;
                    }
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"models":[{"providerId":"fixture","model":{"id":"A","name":"A"}},{"providerId":"fixture","model":{"id":"B","name":"B"}}],"next":null}})).await;
                }
                "session.turn.get" => {
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                }
                "session.model.update" => {
                    updates += 1;
                    let target = request["params"]["modelId"].as_str().unwrap().to_owned();
                    if updates == 1 {
                        send(&mut write,json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":"main","event":{"id":"perm-3","sequence":3,"create_at":1,"type":"permission","name":"changed","data":{"policy":{"preset":"full-access"}}}}})).await;
                    }
                    send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":target},"outcome":"adopted"}})).await;
                }
                "session.model.get" => {
                    if updates == 1 {
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":4,"configuration":{"model":{"providerId":"fixture","modelId":"B"},"capabilitySnapshot":snapshot_b,"modelPreferences":{"reasoningEffort":"max"}}}})).await;
                    } else {
                        emit_newer_on_catalog = true;
                        send(&mut write,json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":5,"configuration":{"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot_a,"modelPreferences":{"reasoningEffort":"low"}}}})).await;
                    }
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);
    send(&mut write,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    assert!(reply(&mut read, 1).await["error"].is_null());
    send(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}})).await;
    assert!(reply(&mut read, 2).await["error"].is_null());

    send(&mut write,json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"B"}})).await;
    let switched = reply(&mut read, 3).await;
    assert!(switched["error"].is_null(), "{switched}");
    assert_eq!(
        option(&switched, "mode")["currentValue"],
        json!("full-access")
    );
    assert_eq!(option(&switched, "model")["currentValue"], json!("B"));
    assert_eq!(option(&switched, "effort")["currentValue"], json!("max"));
    assert_eq!(
        option_values(option(&switched, "effort")),
        ["provider-default", "minimal", "max"]
    );
    let update = config_update(&mut read).await;
    assert_eq!(
        option(&update, "mode")["currentValue"],
        json!("full-access")
    );
    assert_eq!(option(&update, "model")["currentValue"], json!("B"));
    assert_eq!(option(&update, "effort")["currentValue"], json!("max"));

    send(&mut write,json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"A"}})).await;
    let superseded = reply(&mut read, 4).await;
    assert!(superseded["error"].is_null(), "{superseded}");
    assert_eq!(option(&superseded, "model")["currentValue"], json!("B"));
    assert_eq!(
        option(&superseded, "effort")["currentValue"],
        json!("minimal")
    );
    let superseded_update = config_update(&mut read).await;
    assert_eq!(
        option(&superseded_update, "model")["currentValue"],
        json!("B")
    );
    assert_eq!(
        option(&superseded_update, "effort")["currentValue"],
        json!("minimal")
    );

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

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

async fn reply_checked(
    reader: &mut (impl AsyncBufReadExt + Unpin),
    id: u64,
    forbid_boolean: bool,
) -> Value {
    loop {
        let frame = frame(reader).await;
        if forbid_boolean {
            assert_no_boolean_type(&frame);
        }
        if frame["id"] == json!(id) {
            return frame;
        }
    }
}

async fn config_update_checked(
    reader: &mut (impl AsyncBufReadExt + Unpin),
    forbid_boolean: bool,
) -> Value {
    loop {
        let frame = frame(reader).await;
        if forbid_boolean {
            assert_no_boolean_type(&frame);
        }
        if frame["params"]["update"]["sessionUpdate"] == json!("config_option_update") {
            return frame;
        }
    }
}

fn tier_snapshot(
    provider_id: &str,
    model_id: &str,
    reasoning: Value,
    service_tier: Value,
) -> Value {
    let mut snapshot = capability_snapshot(provider_id, model_id, reasoning);
    if !service_tier.is_null() {
        snapshot["serviceTier"] = service_tier;
    }
    snapshot
}

#[tokio::test]
async fn v1_fast_mode_uses_select_without_boolean_capability_and_boolean_with_it() {
    for boolean_cap in [false, true] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = home.path().join("daemon.sock");
        let cwd = std::fs::canonicalize(home.path())
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let listener = UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let daemon_cwd = cwd.clone();
        let (trigger_peer_update, peer_update_ready) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = frame(&mut read).await;
            send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.fork","session.history","session.history.latestTurn","session.input_lookup","session.list","session.methods","session.model.get","session.model.update","session.permission.get","session.permission.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
            let snapshot_a = tier_snapshot(
                "fixture",
                "A",
                json!({"supported":true,"effortOptions":["low","high"]}),
                json!({"supported":true,"default":"priority","options":["default","priority"]}),
            );
            let snapshot_b = tier_snapshot(
                "fixture",
                "B",
                Value::Null,
                json!({"supported":true,"options":["priority"]}),
            );
            let snapshot_c = tier_snapshot(
                "fixture",
                "C",
                Value::Null,
                json!({"supported":true,"options":["default","priority","flex"]}),
            );
            let mut current_model = "A".to_owned();
            let mut current_tier: Option<String> = None;
            let mut sequence = 5u64;
            let mut peer_update_ready = Some(peer_update_ready);
            let configuration = |model: &str, tier: Option<&str>| match model {
                "A" => {
                    let mut config = json!({"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot_a});
                    if let Some(tier) = tier {
                        config["modelPreferences"] = json!({"serviceTier":tier});
                    }
                    config
                }
                "B" => {
                    json!({"model":{"providerId":"fixture","modelId":"B"},"capabilitySnapshot":snapshot_b})
                }
                "C" => {
                    json!({"model":{"providerId":"fixture","modelId":"C"},"capabilitySnapshot":snapshot_c,"modelPreferences":{"serviceTier":"flex"}})
                }
                _ => json!({"model":{"providerId":"fixture","modelId":"D"}}),
            };
            loop {
                let request = if let Some(ready) = peer_update_ready.as_mut() {
                    tokio::select! {
                        Ok(()) = ready => {
                            peer_update_ready = None;
                            sequence += 1;
                            current_tier = Some("default".to_owned());
                            send(&mut write, json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":"main","event":{"id":format!("cfg-{sequence}"),"sequence":sequence,"create_at":1,"type":"context","name":"configured","data":{"provider_id":"fixture","model_id":"A","capability_snapshot":snapshot_a,"model_preferences":{"serviceTier":"default"}}}}})).await;
                            continue;
                        }
                        req = read_frame(&mut read) => match req {
                            Some(req) => req,
                            None => break,
                        }
                    }
                } else {
                    match read_frame(&mut read).await {
                        Some(req) => req,
                        None => break,
                    }
                };
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let id = request["id"].clone();
                match method.as_str() {
                    "session.create" => {
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"session"}}),
                        )
                        .await;
                    }
                    "session.attach" => {
                        let sid = request["params"]["sessionId"].as_str().unwrap();
                        let mut result = json!({"sequence":sequence,"cwd":daemon_cwd,"defaultBranch":{"branchId":"main","sequence":sequence}});
                        let cfg = configuration(&current_model, current_tier.as_deref());
                        result["model"] = cfg["model"].clone();
                        if let Some(s) = cfg.get("capabilitySnapshot") {
                            result["capabilitySnapshot"] = s.clone();
                        }
                        if let Some(p) = cfg.get("modelPreferences") {
                            result["modelPreferences"] = p.clone();
                        }
                        let _ = sid;
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
                    }
                    "session.branches" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":sequence}]}})).await;
                    }
                    "session.history" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":sequence,"nextBefore":null,"nextAfter":sequence}})).await;
                    }
                    "session.methods" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true},{"name":"session.permission.get","mutating":false},{"name":"session.permission.update","mutating":true}]}})).await;
                    }
                    "session.permission.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"version":1,"policy":{"preset":"workspace-write","rules":[]}}})).await;
                    }
                    "provider.models.query" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                            {"providerId":"fixture","model":{"id":"A","name":"A","capabilities":{"reasoning":true},"metadata":{"reasoning":{"supported":true,"effortOptions":["low","high"]},"serviceTier":{"supported":true,"default":"priority","options":["default","priority"]}}}},
                            {"providerId":"fixture","model":{"id":"B","name":"B","metadata":{"serviceTier":{"supported":true,"options":["priority"]}}}},
                            {"providerId":"fixture","model":{"id":"C","name":"C","metadata":{"serviceTier":{"supported":true,"options":["default","priority","flex"]}}}},
                            {"providerId":"fixture","model":{"id":"D","name":"D","metadata":{"serviceTier":{"supported":true,"options":["default","priority"]}}}}
                        ],"next":null}})).await;
                    }
                    "session.model.get" => {
                        let cfg = configuration(&current_model, current_tier.as_deref());
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":sequence,"configuration":cfg}})).await;
                    }
                    "session.model.update" => {
                        sequence += 1;
                        if let Some(model) = request["params"]["modelId"].as_str() {
                            current_model = model.to_owned();
                            current_tier = None;
                        }
                        if let Some(tier) = request["params"]
                            .pointer("/modelPreferences/serviceTier")
                            .and_then(Value::as_str)
                        {
                            current_tier = Some(tier.to_owned());
                        }
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":current_model},"outcome":"adopted"}})).await;
                    }
                    "session.turn.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":sequence,"turn":null,"output":null}})).await;
                    }
                    "session.list" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[{"sessionId":"session","cwd":daemon_cwd,"createdAt":1,"updatedAt":1,"branches":{"defaultBranchId":"main","count":1}}]})).await;
                    }
                    "session.fork" => {
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"forked"}}),
                        )
                        .await;
                    }
                    "session.detach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        });
        let client = Client::connect(&ConnectionConfig {
            endpoint,
            server: Server {
                program: "unused".into(),
                embedded: false,
            },
            profile: Some(DaemonProfile::Product),
            client_kind: "other",
            client_name: "AcpGateway",
            protocol_version: 3,
        })
        .await
        .unwrap();
        let (peer, transport) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let (gateway, finished) = AcpGateway::new(
            client,
            Io {
                reader: Box::new(reader),
                writer: Box::new(writer),
            },
            None,
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        let root = rutis::Ctx::root().unwrap();
        let mounted = root.plugin(gateway);
        (&mounted).await.unwrap();
        let (read, mut write) = tokio::io::split(peer);
        let mut read = BufReader::new(read);

        let caps = if boolean_cap {
            json!({"session":{"configOptions":{"boolean":{}}}})
        } else {
            json!({})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":caps}}),
        )
        .await;
        let init = reply_checked(&mut read, 1, !boolean_cap).await;
        assert!(init["error"].is_null(), "{init}");

        let check_fast = |frame: &Value, expected_on: bool| {
            if !boolean_cap {
                assert_no_boolean_type(frame);
            }
            let opts = frame
                .pointer("/result/configOptions")
                .or_else(|| frame.pointer("/params/update/configOptions"))
                .and_then(Value::as_array)
                .expect("config options");
            let ids: Vec<&str> = opts.iter().map(|o| o["id"].as_str().unwrap()).collect();
            if ids.contains(&"effort") {
                assert_eq!(ids, ["mode", "model", "effort", "fast"], "{frame}");
            } else {
                assert_eq!(ids, ["mode", "model", "fast"], "{frame}");
            }
            let fast = option(frame, "fast");
            assert_eq!(fast["name"], json!("Fast mode"));
            assert_eq!(fast["category"], json!("speed"));
            if boolean_cap {
                assert_eq!(fast["type"], json!("boolean"));
                assert_eq!(fast["currentValue"], json!(expected_on));
            } else {
                assert_eq!(fast["type"], json!("select"));
                assert_eq!(
                    fast["currentValue"],
                    json!(if expected_on { "on" } else { "off" })
                );
                assert_eq!(option_values(fast), ["off", "on"]);
            }
        };

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
        )
        .await;
        let created = reply_checked(&mut read, 2, !boolean_cap).await;
        assert!(created["error"].is_null(), "{created}");
        check_fast(&created, true);

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}}),
        )
        .await;
        let loaded = reply_checked(&mut read, 3, !boolean_cap).await;
        assert!(loaded["error"].is_null(), "{loaded}");
        check_fast(&loaded, true);

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":4,"method":"session/resume","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}}),
        )
        .await;
        let resumed = reply_checked(&mut read, 4, !boolean_cap).await;
        assert!(resumed["error"].is_null(), "{resumed}");
        check_fast(&resumed, true);

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":5,"method":"session/fork","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}}),
        )
        .await;
        let forked = reply_checked(&mut read, 5, !boolean_cap).await;
        assert!(forked["error"].is_null(), "{forked}");
        check_fast(&forked, true);

        let wrong_fast = if boolean_cap {
            json!({"sessionId":"session","configId":"fast","value":"off"})
        } else {
            json!({"sessionId":"session","configId":"fast","type":"boolean","value":false})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":6,"method":"session/set_config_option","params":wrong_fast}),
        )
        .await;
        assert_eq!(
            reply_checked(&mut read, 6, !boolean_cap).await["error"]["code"],
            json!(-32602)
        );

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":7,"method":"session/set_config_option","params":{"sessionId":"session","configId":"effort","type":"boolean","value":true}}),
        )
        .await;
        assert_eq!(
            reply_checked(&mut read, 7, !boolean_cap).await["error"]["code"],
            json!(-32602)
        );

        if !boolean_cap {
            send(
                &mut write,
                json!({"jsonrpc":"2.0","id":8,"method":"session/set_config_option","params":{"sessionId":"session","configId":"fast","value":"priority"}}),
            )
            .await;
            assert_eq!(
                reply_checked(&mut read, 8, true).await["error"]["code"],
                json!(-32602)
            );
        }

        let set_off = if boolean_cap {
            json!({"sessionId":"session","configId":"fast","type":"boolean","value":false})
        } else {
            json!({"sessionId":"session","configId":"fast","value":"off"})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":9,"method":"session/set_config_option","params":set_off}),
        )
        .await;
        let turned_off = reply_checked(&mut read, 9, !boolean_cap).await;
        assert!(turned_off["error"].is_null(), "{turned_off}");
        check_fast(&turned_off, false);
        let off_update = config_update_checked(&mut read, !boolean_cap).await;
        check_fast(&off_update, false);

        let set_on = if boolean_cap {
            json!({"sessionId":"session","configId":"fast","type":"boolean","value":true})
        } else {
            json!({"sessionId":"session","configId":"fast","value":"on"})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":10,"method":"session/set_config_option","params":set_on}),
        )
        .await;
        let turned_on = reply_checked(&mut read, 10, !boolean_cap).await;
        assert!(turned_on["error"].is_null(), "{turned_on}");
        check_fast(&turned_on, true);
        let on_update = config_update_checked(&mut read, !boolean_cap).await;
        check_fast(&on_update, true);
        trigger_peer_update.send(()).unwrap();
        let peer_update = config_update_checked(&mut read, !boolean_cap).await;
        check_fast(&peer_update, false);

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":11,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"B"}}),
        )
        .await;
        let to_b = reply_checked(&mut read, 11, !boolean_cap).await;
        assert!(to_b["error"].is_null(), "{to_b}");
        assert!(maybe_option(&to_b, "fast").is_none(), "{to_b}");
        let b_update = config_update_checked(&mut read, !boolean_cap).await;
        assert!(maybe_option(&b_update, "fast").is_none(), "{b_update}");

        let try_set_on = if boolean_cap {
            json!({"sessionId":"session","configId":"fast","type":"boolean","value":true})
        } else {
            json!({"sessionId":"session","configId":"fast","value":"on"})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":12,"method":"session/set_config_option","params":try_set_on}),
        )
        .await;
        assert_eq!(
            reply_checked(&mut read, 12, !boolean_cap).await["error"]["code"],
            json!(-32602)
        );

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":13,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"C"}}),
        )
        .await;
        let to_c = reply_checked(&mut read, 13, !boolean_cap).await;
        assert!(to_c["error"].is_null(), "{to_c}");
        check_fast(&to_c, false);
        let c_update = config_update_checked(&mut read, !boolean_cap).await;
        check_fast(&c_update, false);

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":14,"method":"session/set_config_option","params":{"sessionId":"session","configId":"model","value":"D"}}),
        )
        .await;
        let to_d = reply_checked(&mut read, 14, !boolean_cap).await;
        assert!(to_d["error"].is_null(), "{to_d}");
        assert!(
            maybe_option(&to_d, "fast").is_none(),
            "v1 must omit fast when capability_snapshot is absent: {to_d}"
        );

        drop(read);
        let _ = write.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
        mounted.dispose().await.unwrap();
        root.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn v1_fast_mode_reconnect_never_sends_boolean_without_capability() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = home.path().to_str().unwrap().to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let (drop_first, drop_ready) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut drop_ready = Some(drop_ready);
        let snapshot = tier_snapshot(
            "fixture",
            "A",
            Value::Null,
            json!({"supported":true,"options":["default","priority"]}),
        );
        for connection in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = frame(&mut read).await;
            send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
            let tier = if connection == 0 {
                "default"
            } else {
                "priority"
            };
            let mut drop_signal = drop_ready.take();
            loop {
                let request = if let Some(signal) = drop_signal.as_mut() {
                    tokio::select! {
                        _ = signal => break,
                        req = read_frame(&mut read) => match req {
                            Some(req) => req,
                            None => break,
                        }
                    }
                } else {
                    match read_frame(&mut read).await {
                        Some(req) => req,
                        None => break,
                    }
                };
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let id = request["id"].clone();
                match method.as_str() {
                    "session.attach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"A"},"capabilitySnapshot":snapshot,"modelPreferences":{"serviceTier":tier},"defaultBranch":{"branchId":"main","sequence":2}}})).await;
                    }
                    "session.branches" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                    }
                    "session.history" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                    }
                    "session.methods" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                    }
                    "provider.models.query" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"models":[{"providerId":"fixture","model":{"id":"A","name":"A","metadata":{"serviceTier":{"supported":true,"options":["default","priority"]}}}}],"next":null}})).await;
                    }
                    "session.turn.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                    }
                    "session.detach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                        break;
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        }
    });
    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    assert_no_boolean_type(&reply(&mut read, 1).await);
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session","cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    let loaded = reply(&mut read, 2).await;
    assert_no_boolean_type(&loaded);
    assert_eq!(option(&loaded, "fast")["type"], json!("select"));
    assert_eq!(option(&loaded, "fast")["currentValue"], json!("off"));

    drop_first.send(()).unwrap();
    let recovered = config_update(&mut read).await;
    assert_no_boolean_type(&recovered);
    assert_eq!(
        recovered["params"]["update"]["_meta"]["dim/history"]["replace"],
        json!(true)
    );
    assert_eq!(option(&recovered, "fast")["type"], json!("select"));
    assert_eq!(option(&recovered, "fast")["currentValue"], json!("on"));

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn v1_session_config_fast_applies_on_new_and_checks_load_resume_fork() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = std::fs::canonicalize(home.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.attach.expectedConfig","session.branches","session.detach","session.fork","session.fork.expectedConfig","session.history","session.history.latestTurn","session.input_lookup","session.list","session.methods","session.model.get","session.model.preview","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let fast_snap = tier_snapshot(
            "fixture",
            "fast-model",
            Value::Null,
            json!({"supported":true,"options":["default","priority"]}),
        );
        let fast_default_on_snap = tier_snapshot(
            "fixture",
            "fast-default-on",
            Value::Null,
            json!({"supported":true,"default":"priority","options":["default","priority"]}),
        );
        let plain_snap = capability_snapshot("fixture", "plain-model", Value::Null);
        let mut created_models: std::collections::HashMap<String, String> = Default::default();
        let mut current_tiers: std::collections::HashMap<String, String> = Default::default();
        let mut updated_tiers: Vec<(String, String)> = Vec::new();
        let mut created_count = 0usize;
        let mut forks = 0usize;
        let mut detaches = 0usize;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                        {"providerId":"fixture","model":{"id":"fast-model","name":"Fast"}},
                        {"providerId":"fixture","model":{"id":"fast-default-on","name":"Fast On"}},
                        {"providerId":"fixture","model":{"id":"plain-model","name":"Plain"}}
                    ],"next":null}}),
                    )
                    .await;
                }
                "session.model.preview" => {
                    panic!(
                        "v1 session/new must not precheck with session.model.preview: {request}"
                    );
                }
                "session.create" => {
                    assert!(
                        request["params"]
                            .pointer("/modelPreferences/serviceTier")
                            .is_none(),
                        "session.create must not carry serviceTier: {request}"
                    );
                    let chosen = request["params"]
                        .pointer("/model/modelId")
                        .and_then(Value::as_str)
                        .unwrap_or("fast-model")
                        .to_owned();
                    created_count += 1;
                    let sid = format!("s-{created_count}");
                    created_models.insert(sid.clone(), chosen);
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":sid}}),
                    )
                    .await;
                }
                "session.attach" => {
                    assert!(
                        request["params"].get("expectedConfig").is_none(),
                        "fast expectation stays gateway-side without altering wire expectedConfig: {request}"
                    );
                    let sid = request["params"]["sessionId"].as_str().unwrap();
                    if sid == "plain-session" {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"plain-model"},"capabilitySnapshot":plain_snap,"defaultBranch":{"branchId":"main","sequence":2}}})).await;
                    } else if let Some(model) = created_models.get(sid) {
                        let snap = match model.as_str() {
                            "fast-default-on" => &fast_default_on_snap,
                            "plain-model" => &plain_snap,
                            _ => &fast_snap,
                        };
                        let mut result = json!({"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":model},"capabilitySnapshot":snap,"defaultBranch":{"branchId":"main","sequence":2}});
                        if let Some(tier) = current_tiers.get(sid) {
                            result["modelPreferences"] = json!({"serviceTier":tier});
                        }
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
                    } else {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"modelPreferences":{"serviceTier":"priority"},"defaultBranch":{"branchId":"main","sequence":2}}})).await;
                    }
                }
                "session.branches" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                }
                "session.methods" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "session.model.update" => {
                    let sid = request["params"]["sessionId"].as_str().unwrap().to_owned();
                    let tier = request["params"]
                        .pointer("/modelPreferences/serviceTier")
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_owned();
                    let model = created_models
                        .get(&sid)
                        .cloned()
                        .unwrap_or_else(|| "fast-model".to_owned());
                    updated_tiers.push((sid.clone(), tier.clone()));
                    current_tiers.insert(sid, tier);
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":model},"outcome":"adopted"}})).await;
                }
                "session.model.get" => {
                    let sid = request["params"]["sessionId"].as_str().unwrap();
                    let cfg = if sid == "plain-session" {
                        json!({"model":{"providerId":"fixture","modelId":"plain-model"},"capabilitySnapshot":plain_snap})
                    } else if let Some(model) = created_models.get(sid) {
                        let snap = match model.as_str() {
                            "fast-default-on" => &fast_default_on_snap,
                            "plain-model" => &plain_snap,
                            _ => &fast_snap,
                        };
                        let mut cfg = json!({"model":{"providerId":"fixture","modelId":model},"capabilitySnapshot":snap});
                        if let Some(tier) = current_tiers.get(sid) {
                            cfg["modelPreferences"] = json!({"serviceTier":tier});
                        }
                        cfg
                    } else {
                        json!({"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"modelPreferences":{"serviceTier":"priority"}})
                    };
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":3,"configuration":cfg}})).await;
                }
                "session.turn.get" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                }
                "session.list" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[
                        {"sessionId":"fast-session","cwd":daemon_cwd,"createdAt":1,"updatedAt":1,"branches":{"defaultBranchId":"main","count":1}},
                        {"sessionId":"plain-session","cwd":daemon_cwd,"createdAt":1,"updatedAt":1,"branches":{"defaultBranchId":"main","count":1}}
                    ]})).await;
                }
                "session.fork" => {
                    forks += 1;
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":format!("fork-{forks}")}})).await;
                }
                "session.detach" => {
                    detaches += 1;
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
        assert_eq!(
            updated_tiers,
            vec![
                ("s-1".into(), "priority".into()),
                ("s-2".into(), "default".into()),
                ("s-3".into(), "priority".into()),
            ]
        );
        assert_eq!(
            forks, 2,
            "mismatched fast fork must never call session.fork"
        );
        assert!(detaches >= 2, "mismatched fast load/resume must detach");
    });

    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    assert!(reply(&mut read, 1).await["error"].is_null());

    for (index, bad) in [json!("priority"), json!(""), json!(123), Value::Null]
        .into_iter()
        .enumerate()
    {
        let id = 10 + index as u64;
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":bad}}}}}}),
        )
        .await;
        assert_eq!(reply(&mut read, id).await["error"]["code"], json!(-32602));
    }

    for (id, model, fast, expected) in [
        (20, "fast-model", json!(true), Some("on")),
        (21, "fast-default-on", json!("off"), Some("off")),
        (22, "fast-model", json!("on"), Some("on")),
        (23, "plain-model", json!(true), None),
    ] {
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"modelId":model,"configOptionValues":{"fast":fast}}}}}}),
        )
        .await;
        let created = reply(&mut read, id).await;
        assert!(created["error"].is_null(), "{id}: {created}");
        assert_eq!(
            maybe_option(&created, "fast").and_then(|o| o["currentValue"].as_str()),
            expected,
            "{id}: {created}"
        );
    }

    for (id, method) in [(30, "session/load"), (31, "session/resume")] {
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":"fast-session","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}}}),
        )
        .await;
        let mismatch = reply(&mut read, id).await;
        assert_eq!(
            mismatch["error"]["data"]["code"],
            json!("native_error"),
            "{method}: {mismatch}"
        );
        assert_eq!(
            mismatch["error"]["data"]["nativeAppError"],
            json!("session_config_mismatch"),
            "{method}: {mismatch}"
        );
    }

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":32,"method":"session/fork","params":{"sessionId":"fast-session","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":"off"}}}}}}),
    )
    .await;
    let fork_mismatch = reply(&mut read, 32).await;
    assert_eq!(
        fork_mismatch["error"]["data"]["code"],
        json!("native_error")
    );
    assert_eq!(
        fork_mismatch["error"]["data"]["nativeAppError"],
        json!("session_config_mismatch")
    );

    for (id, method, sid, fast) in [
        (33, "session/load", "fast-session", json!("on")),
        (34, "session/resume", "fast-session", json!(true)),
        (35, "session/fork", "fast-session", json!(true)),
        (36, "session/load", "plain-session", json!(true)),
        (37, "session/fork", "plain-session", json!("on")),
    ] {
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":sid,"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":fast}}}}}}),
        )
        .await;
        let ok = reply(&mut read, id).await;
        assert!(ok["error"].is_null(), "{id} {method}: {ok}");
    }

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn v2_fast_mode_omitted_without_snapshot_and_for_external_agent() {
    for external_agent in [None, Some("external-agent")] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = home.path().join("daemon.sock");
        let cwd = home.path().to_str().unwrap().to_owned();
        let listener = UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let daemon_cwd = cwd.clone();
        let agent_field = external_agent.map(str::to_owned);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = frame(&mut read).await;
            send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":[
                "session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.input.acrossBranches","session.methods","session.model.get","session.model.preview","session.model.update","session.stop","session.stop.submissionId","session.stop.turnId","session.submit","session.submit.requireDefault","session.turn.get","session.approval.turn","session.tool.live","session.additionalDirectories","session.collaboration.cancel.appendReportFor","session.collaboration.cancel.requestEventId","provider.models.query"
            ]}})).await;
            while let Some(request) = read_frame(&mut read).await {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let id = request["id"].clone();
                match method.as_str() {
                    "provider.models.query" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                            {"providerId":"fixture","model":{"id":"fast-nosnap","name":"Fast","metadata":{"serviceTier":{"supported":true,"default":"priority","options":["default","priority"]}}}}
                        ],"next":null}})).await;
                    }
                    "session.model.preview" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"fast-nosnap"},"permissionPolicy":{"preset":"workspace-write","rules":[]}}})).await;
                    }
                    "session.create" => {
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"session"}}),
                        )
                        .await;
                    }
                    "session.attach" => {
                        let mut result = json!({"sequence":1,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"fast-nosnap"},"defaultBranch":{"branchId":"main","sequence":1}});
                        if let Some(agent) = &agent_field {
                            result["agentId"] = json!(agent);
                        }
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
                    }
                    "session.branches" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":1}]}})).await;
                    }
                    "session.history" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":1,"nextBefore":null,"nextAfter":1}})).await;
                    }
                    "session.methods" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                    }
                    "session.turn.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":1,"turn":null,"output":null}})).await;
                    }
                    "session.detach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                        break;
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        });
        let client = Client::connect(&ConnectionConfig {
            endpoint,
            server: Server {
                program: "unused".into(),
                embedded: false,
            },
            profile: Some(DaemonProfile::Product),
            client_kind: "other",
            client_name: "AcpGateway",
            protocol_version: 3,
        })
        .await
        .unwrap();
        let (peer, transport) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let (gateway, finished) = AcpGateway::new(
            client,
            Io {
                reader: Box::new(reader),
                writer: Box::new(writer),
            },
            external_agent.map(str::to_owned),
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        let root = rutis::Ctx::root().unwrap();
        let mounted = root.plugin(gateway.protocols(dim_acp::Protocols::Auto));
        (&mounted).await.unwrap();
        let (read, mut write) = tokio::io::split(peer);
        let mut read = BufReader::new(read);

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"test","version":"1"}}}),
        )
        .await;
        assert_eq!(
            reply(&mut read, 1).await["result"]["protocolVersion"],
            json!(2)
        );

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"session/options","params":{"cwd":cwd}}),
        )
        .await;
        let preview = reply(&mut read, 2).await;
        assert!(
            !preview["result"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["configId"] == "fast"),
            "{external_agent:?}: {preview}"
        );

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":cwd}}),
        )
        .await;
        let created = reply(&mut read, 3).await;
        assert!(
            !created["result"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["configId"] == "fast"),
            "{external_agent:?}: {created}"
        );

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"session","configId":"fast","type":"boolean","value":true}}),
        )
        .await;
        assert_eq!(
            reply(&mut read, 4).await["error"]["code"],
            json!(-32602),
            "{external_agent:?}"
        );

        drop(read);
        let _ = write.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
        mounted.dispose().await.unwrap();
        root.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

async fn read_unbounded(reader: &mut (impl AsyncBufReadExt + Unpin)) -> Option<Value> {
    let mut line = String::new();
    let read = reader.read_line(&mut line).await.unwrap();
    (read > 0).then(|| serde_json::from_str(&line).unwrap())
}

async fn reply_unbounded(reader: &mut (impl AsyncBufReadExt + Unpin), id: u64) -> Value {
    loop {
        let frame = read_unbounded(reader).await.expect("the peer stays open");
        if frame["id"] == json!(id) {
            return frame;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn new_session_sets_fast_after_create_without_precheck_and_fails_when_unconfirmed() {
    for protocol in [1u32, 2u32] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = home.path().join("daemon.sock");
        let cwd = std::fs::canonicalize(home.path())
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let listener = UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let daemon_cwd = cwd.clone();
        let (hang_seen_tx, hang_seen_rx) = oneshot::channel::<()>();
        let (late_hang_seen_tx, late_hang_seen_rx) = oneshot::channel::<()>();
        let (release_late_reply_tx, release_late_reply_rx) = oneshot::channel::<()>();
        let (late_reply_sent_tx, late_reply_sent_rx) = oneshot::channel::<()>();
        let (s2_detached_tx, s2_detached_rx) = oneshot::channel::<()>();
        let (s3_detached_tx, s3_detached_rx) = oneshot::channel::<()>();
        let (s4_detached_tx, s4_detached_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = read_unbounded(&mut read).await.unwrap();
            send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":[
                "session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.input.acrossBranches","session.methods","session.model.get","session.model.preview","session.model.update","session.stop","session.stop.submissionId","session.stop.turnId","session.submit","session.submit.requireDefault","session.turn.get","session.approval.turn","session.tool.live","session.additionalDirectories","session.collaboration.cancel.appendReportFor","session.collaboration.cancel.requestEventId","provider.models.query","provider.selection"
            ]}})).await;
            let fast_snap = tier_snapshot(
                "fixture",
                "fast-model",
                Value::Null,
                json!({"supported":true,"default":"priority","options":["default","priority"]}),
            );
            let mut created_count = 0usize;
            let mut current_tier: std::collections::HashMap<String, Option<String>> =
                Default::default();
            let mut update_calls: std::collections::HashMap<String, usize> = Default::default();
            let mut hang_seen_tx = Some(hang_seen_tx);
            let mut late_hang_seen_tx = Some(late_hang_seen_tx);
            let mut release_late_reply_rx = Some(release_late_reply_rx);
            let mut late_reply_sent_tx = Some(late_reply_sent_tx);
            let mut held_late_update: Option<(Value, String)> = None;
            let mut s2_detached_tx = Some(s2_detached_tx);
            let mut s3_detached_tx = Some(s3_detached_tx);
            let mut s4_detached_tx = Some(s4_detached_tx);
            loop {
                let request = if let Some(rx) = release_late_reply_rx.as_mut() {
                    tokio::select! {
                        Ok(()) = rx => {
                            release_late_reply_rx = None;
                            let (late_id, late_tier) = held_late_update.take().unwrap();
                            current_tier.insert("s-4".to_owned(), Some(late_tier));
                            send(&mut write, json!({"jsonrpc":"2.0","id":late_id,"result":{"model":{"providerId":"fixture","modelId":"fast-model"},"outcome":"adopted"}})).await;
                            if let Some(tx) = late_reply_sent_tx.take() {
                                let _ = tx.send(());
                            }
                            continue;
                        }
                        req = read_unbounded(&mut read) => match req {
                            Some(req) => req,
                            None => break,
                        }
                    }
                } else {
                    match read_unbounded(&mut read).await {
                        Some(req) => req,
                        None => break,
                    }
                };
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let id = request["id"].clone();
                match method.as_str() {
                    "session.model.preview" | "provider.selection" => {
                        panic!("fast-only session/new must not precheck with {method}: {request}");
                    }
                    "session.submit" => {
                        panic!("must not submit prompt for failed session/new: {request}");
                    }
                    "session.delete" => {
                        panic!("must not delete created session on fast update failure: {request}");
                    }
                    "provider.models.query" => {
                        assert!(
                            created_count > 0,
                            "provider.models.query must not run before session.create"
                        );
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                            {"providerId":"fixture","model":{"id":"fast-model","name":"Fast"}}
                        ],"next":null}}),
                        )
                        .await;
                    }
                    "session.create" => {
                        assert!(
                            request["params"]
                                .pointer("/modelPreferences/serviceTier")
                                .is_none(),
                            "session.create must not carry serviceTier: {request}"
                        );
                        created_count += 1;
                        let sid = format!("s-{created_count}");
                        current_tier.insert(sid.clone(), None);
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":sid}}),
                        )
                        .await;
                    }
                    "session.attach" => {
                        let sid = request["params"]["sessionId"].as_str().unwrap();
                        let mut result = json!({"sequence":1,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"defaultBranch":{"branchId":"main","sequence":1}});
                        if let Some(Some(tier)) = current_tier.get(sid) {
                            result["modelPreferences"] = json!({"serviceTier":tier});
                        }
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
                    }
                    "session.branches" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":1}]}})).await;
                    }
                    "session.history" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":1,"nextBefore":null,"nextAfter":1,"done":true}})).await;
                    }
                    "session.methods" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                    }
                    "session.turn.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":1,"turn":null,"output":null}})).await;
                    }
                    "session.additional_directories.set" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    }
                    "session.list" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[
                            {"sessionId":"s-4","cwd":daemon_cwd,"createdAt":1,"updatedAt":1,"attachedClients":1,"branches":{"defaultBranchId":"main","count":1}}
                        ]})).await;
                    }
                    "session.stop" => {
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"stopped":false}}),
                        )
                        .await;
                    }
                    "session.idle" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    }
                    "session.model.update" => {
                        let sid = request["params"]["sessionId"].as_str().unwrap().to_owned();
                        assert_ne!(
                            sid, "s-5",
                            "ordinary session/new without fast must not call session.model.update"
                        );
                        let tier = request["params"]
                            .pointer("/modelPreferences/serviceTier")
                            .and_then(Value::as_str)
                            .unwrap()
                            .to_owned();
                        let attempt = update_calls.entry(sid.clone()).or_default();
                        *attempt += 1;
                        match sid.as_str() {
                            "s-1" => {
                                assert_eq!(*attempt, 1);
                                assert_eq!(tier, "default");
                                current_tier.insert(sid, Some(tier));
                                send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"fast-model"},"outcome":"adopted"}})).await;
                            }
                            "s-2" => {
                                assert_eq!(*attempt, 1, "must not retry failed fast update");
                                assert_eq!(tier, "default");
                                send(&mut write, json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"tier update rejected","data":{"appError":"provider_failed"}}})).await;
                            }
                            "s-3" => {
                                assert_eq!(*attempt, 1, "must not retry timed out fast update");
                                assert_eq!(tier, "default");
                                if let Some(tx) = hang_seen_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            "s-4" if *attempt == 1 => {
                                assert_eq!(tier, "default");
                                held_late_update = Some((id, tier));
                                if let Some(tx) = late_hang_seen_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            "s-4" => {
                                assert_eq!(tier, "default");
                                assert_eq!(
                                    current_tier.get("s-4").and_then(Option::as_deref),
                                    Some("default")
                                );
                                send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"fast-model"},"outcome":"unchanged"}})).await;
                            }
                            other => panic!("unexpected session.model.update for {other}"),
                        }
                    }
                    "session.model.get" => {
                        let sid = request["params"]["sessionId"].as_str().unwrap();
                        let through = request["params"]
                            .get("through")
                            .and_then(Value::as_u64)
                            .unwrap_or(2);
                        let mut config = json!({"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap});
                        if let Some(Some(tier)) = current_tier.get(sid) {
                            config["modelPreferences"] = json!({"serviceTier":tier});
                        }
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":through,"configuration":config}})).await;
                    }
                    "session.detach" => {
                        let sid = request["params"]["sessionId"].as_str().unwrap();
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                        match sid {
                            "s-2" => {
                                if let Some(tx) = s2_detached_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            "s-3" => {
                                if let Some(tx) = s3_detached_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            "s-4" => {
                                if let Some(tx) = s4_detached_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            _ => {}
                        }
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        });

        let client = Client::connect(&ConnectionConfig {
            endpoint,
            server: Server {
                program: "unused".into(),
                embedded: false,
            },
            profile: Some(DaemonProfile::Product),
            client_kind: "other",
            client_name: "AcpGateway",
            protocol_version: 3,
        })
        .await
        .unwrap();
        let (peer, transport) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let (gateway, finished) = AcpGateway::new(
            client,
            Io {
                reader: Box::new(reader),
                writer: Box::new(writer),
            },
            None,
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        let root = rutis::Ctx::root().unwrap();
        let mounted = root.plugin(gateway.protocols(dim_acp::Protocols::Auto));
        (&mounted).await.unwrap();
        let (read, mut write) = tokio::io::split(peer);
        let mut read = BufReader::new(read);

        let init_params = if protocol == 2 {
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"}})
        } else {
            json!({"protocolVersion":1,"clientCapabilities":{}})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":init_params}),
        )
        .await;
        assert!(reply_unbounded(&mut read, 1).await["error"].is_null());

        let new_with_fast_off = || {
            if protocol == 2 {
                json!({"cwd":cwd,"configOptions":[{"configId":"fast","type":"boolean","value":false}]})
            } else {
                json!({"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}})
            }
        };
        let resume_plain = |sid: &str| {
            if protocol == 2 {
                json!({"sessionId":sid,"cwd":cwd})
            } else {
                json!({"sessionId":sid,"cwd":cwd,"mcpServers":[]})
            }
        };
        let resume_with_fast_off = |sid: &str| {
            if protocol == 2 {
                json!({"sessionId":sid,"cwd":cwd,"configOptions":[{"configId":"fast","type":"boolean","value":false}]})
            } else {
                json!({"sessionId":sid,"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}})
            }
        };
        let fast_value = |frame: &Value| -> Value {
            let key = if protocol == 2 { "configId" } else { "id" };
            frame
                .pointer("/result/configOptions")
                .or_else(|| frame.pointer("/params/update/configOptions"))
                .and_then(Value::as_array)
                .unwrap()
                .iter()
                .find(|o| o[key] == "fast")
                .unwrap()["currentValue"]
                .clone()
        };
        let on_val = if protocol == 2 {
            json!(true)
        } else {
            json!("on")
        };
        let off_val = if protocol == 2 {
            json!(false)
        } else {
            json!("off")
        };

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":new_with_fast_off()}),
        )
        .await;
        let ok_set = reply_unbounded(&mut read, 2).await;
        assert!(ok_set["error"].is_null(), "v{protocol}: {ok_set}");
        assert_eq!(fast_value(&ok_set), off_val, "v{protocol}: {ok_set}");

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":new_with_fast_off()}),
        )
        .await;
        let failed_set = reply_unbounded(&mut read, 3).await;
        assert_eq!(
            failed_set["error"]["code"],
            json!(-32602),
            "v{protocol}: {failed_set}"
        );
        assert_eq!(
            failed_set["error"]["message"],
            json!("tier update rejected"),
            "v{protocol}: {failed_set}"
        );
        assert_eq!(
            failed_set["error"]["data"],
            json!({"code":"native_error","nativeAppError":"provider_failed","sessionId":"s-2"}),
            "v{protocol}: {failed_set}"
        );
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s-2","prompt":[{"type":"text","text":"must not run"}]}}),
        )
        .await;
        let prompt_rejected = reply_unbounded(&mut read, 4).await;
        assert!(
            prompt_rejected["error"].is_object(),
            "v{protocol}: {prompt_rejected}"
        );
        s2_detached_rx.await.unwrap();
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":5,"method":"session/resume","params":resume_plain("s-2")}),
        )
        .await;
        let reopened_s2 = reply_unbounded(&mut read, 5).await;
        assert!(reopened_s2["error"].is_null(), "v{protocol}: {reopened_s2}");
        assert_eq!(
            fast_value(&reopened_s2),
            on_val,
            "v{protocol}: {reopened_s2}"
        );

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":6,"method":"session/new","params":new_with_fast_off()}),
        )
        .await;
        hang_seen_rx.await.unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        let timed_out_set = reply_unbounded(&mut read, 6).await;
        assert_eq!(
            timed_out_set["error"]["code"],
            json!(-32001),
            "v{protocol}: {timed_out_set}"
        );
        assert_eq!(
            timed_out_set["error"]["message"],
            json!("Timed out waiting for fast mode confirmation"),
            "v{protocol}: {timed_out_set}"
        );
        assert_eq!(
            timed_out_set["error"]["data"],
            json!({"sessionId":"s-3"}),
            "v{protocol}: {timed_out_set}"
        );
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{"sessionId":"s-3","prompt":[{"type":"text","text":"must not run"}]}}),
        )
        .await;
        let prompt_timed_out = reply_unbounded(&mut read, 7).await;
        assert!(
            prompt_timed_out["error"].is_object(),
            "v{protocol}: {prompt_timed_out}"
        );
        s3_detached_rx.await.unwrap();

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":8,"method":"session/new","params":new_with_fast_off()}),
        )
        .await;
        late_hang_seen_rx.await.unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        let late_timed_out = reply_unbounded(&mut read, 8).await;
        assert_eq!(
            late_timed_out["error"]["code"],
            json!(-32001),
            "v{protocol}: {late_timed_out}"
        );
        assert_eq!(
            late_timed_out["error"]["message"],
            json!("Timed out waiting for fast mode confirmation"),
            "v{protocol}: {late_timed_out}"
        );
        assert_eq!(
            late_timed_out["error"]["data"],
            json!({"sessionId":"s-4"}),
            "v{protocol}: {late_timed_out}"
        );
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":9,"method":"session/prompt","params":{"sessionId":"s-4","prompt":[{"type":"text","text":"must not run"}]}}),
        )
        .await;
        let prompt_late = reply_unbounded(&mut read, 9).await;
        assert!(
            prompt_late["error"].is_object(),
            "v{protocol}: {prompt_late}"
        );
        s4_detached_rx.await.unwrap();

        release_late_reply_tx.send(()).unwrap();
        late_reply_sent_rx.await.unwrap();

        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":10,"method":"session/resume","params":resume_plain("s-4")}),
        )
        .await;
        let reopened_plain = reply_unbounded(&mut read, 10).await;
        assert!(
            reopened_plain["error"].is_null(),
            "v{protocol}: {reopened_plain}"
        );
        assert_eq!(
            fast_value(&reopened_plain),
            off_val,
            "v{protocol}: {reopened_plain}"
        );

        if protocol == 2 {
            send(
                &mut write,
                json!({"jsonrpc":"2.0","id":11,"method":"session/close","params":{"sessionId":"s-4"}}),
            )
            .await;
            let closed = reply_unbounded(&mut read, 11).await;
            assert!(closed["error"].is_null(), "v{protocol}: {closed}");
        }
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":12,"method":"session/resume","params":resume_with_fast_off("s-4")}),
        )
        .await;
        let reopened_fast = reply_unbounded(&mut read, 12).await;
        assert!(
            reopened_fast["error"].is_null(),
            "v{protocol}: {reopened_fast}"
        );
        assert_eq!(
            fast_value(&reopened_fast),
            off_val,
            "v{protocol}: {reopened_fast}"
        );

        let plain_new = if protocol == 2 {
            json!({"cwd":cwd})
        } else {
            json!({"cwd":cwd,"mcpServers":[]})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":13,"method":"session/new","params":plain_new}),
        )
        .await;
        let plain = reply_unbounded(&mut read, 13).await;
        assert!(plain["error"].is_null(), "v{protocol}: {plain}");
        assert_eq!(fast_value(&plain), on_val, "v{protocol}: {plain}");

        drop(read);
        let _ = write.shutdown().await;
        let _ = finished.await;
        mounted.dispose().await.unwrap();
        root.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn new_session_with_fast_succeeds_when_default_model_changes_to_unsupported_before_create() {
    for protocol in [1u32, 2u32] {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = home.path().join("daemon.sock");
        let cwd = std::fs::canonicalize(home.path())
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let listener = UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let daemon_cwd = cwd.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let hello = frame(&mut read).await;
            send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":[
                "session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.input.acrossBranches","session.methods","session.model.get","session.model.preview","session.model.update","session.permission.get","session.permission.update","session.stop","session.stop.submissionId","session.stop.turnId","session.submit","session.submit.requireDefault","session.turn.get","session.approval.turn","session.tool.live","session.additionalDirectories","session.collaboration.cancel.appendReportFor","session.collaboration.cancel.requestEventId","provider.models.query"
            ]}})).await;
            let fast_snap = tier_snapshot(
                "fixture",
                "fast-model",
                Value::Null,
                json!({"supported":true,"options":["default","priority"]}),
            );
            let plain_snap = capability_snapshot("fixture", "plain-model", Value::Null);
            while let Some(request) = read_frame(&mut read).await {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let id = request["id"].clone();
                match method.as_str() {
                    "provider.models.query" => {
                        send(
                            &mut write,
                            json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                            {"providerId":"fixture","model":{"id":"fast-model","name":"Fast"}},
                            {"providerId":"fixture","model":{"id":"plain-model","name":"Plain"}}
                        ],"next":null}}),
                        )
                        .await;
                    }
                    "session.model.preview" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"permissionPolicy":{"preset":"workspace-write","rules":[]}}})).await;
                    }
                    "session.create" => {
                        if request["params"]
                            .pointer("/modelPreferences/serviceTier")
                            .is_some()
                        {
                            send(&mut write, json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"plain-model does not support serviceTier"}})).await;
                        } else {
                            send(
                                &mut write,
                                json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"switched"}}),
                            )
                            .await;
                        }
                    }
                    "session.attach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":1,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"plain-model"},"capabilitySnapshot":plain_snap,"defaultBranch":{"branchId":"main","sequence":1}}})).await;
                    }
                    "session.branches" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":1}]}})).await;
                    }
                    "session.history" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":1,"nextBefore":null,"nextAfter":1}})).await;
                    }
                    "session.methods" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true},{"name":"session.permission.get","mutating":false},{"name":"session.permission.update","mutating":true}]}})).await;
                    }
                    "session.permission.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"version":1,"policy":{"preset":"read-only","rules":[]}}})).await;
                    }
                    "session.turn.get" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":1,"turn":null,"output":null}})).await;
                    }
                    "session.model.update" => {
                        panic!(
                            "must not call session.model.update when created model lacks fast: {request}"
                        );
                    }
                    "session.detach" => {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                        break;
                    }
                    other => panic!("unexpected {other}: {request}"),
                }
            }
        });

        let client = Client::connect(&ConnectionConfig {
            endpoint,
            server: Server {
                program: "unused".into(),
                embedded: false,
            },
            profile: Some(DaemonProfile::Product),
            client_kind: "other",
            client_name: "AcpGateway",
            protocol_version: 3,
        })
        .await
        .unwrap();
        let (peer, transport) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(transport);
        let (gateway, finished) = AcpGateway::new(
            client,
            Io {
                reader: Box::new(reader),
                writer: Box::new(writer),
            },
            None,
            env!("CARGO_PKG_VERSION").to_owned(),
        );
        let root = rutis::Ctx::root().unwrap();
        let mounted = root.plugin(gateway.protocols(dim_acp::Protocols::Auto));
        (&mounted).await.unwrap();
        let (read, mut write) = tokio::io::split(peer);
        let mut read = BufReader::new(read);

        let init_params = if protocol == 2 {
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"}})
        } else {
            json!({"protocolVersion":1,"clientCapabilities":{}})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":init_params}),
        )
        .await;
        assert!(reply(&mut read, 1).await["error"].is_null());

        let new_params = if protocol == 2 {
            json!({"cwd":cwd,"configOptions":[
                {"configId":"mode","type":"id","value":"read-only"},
                {"configId":"fast","type":"boolean","value":true}
            ]})
        } else {
            json!({"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"mode":"read-only","fast":true}}}}})
        };
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":new_params}),
        )
        .await;
        let created = reply(&mut read, 2).await;
        assert!(created["error"].is_null(), "v{protocol}: {created}");
        let key = if protocol == 2 { "configId" } else { "id" };
        let opts = created["result"]["configOptions"].as_array().unwrap();
        assert!(!opts.iter().any(|o| o[key] == "fast"), "{created}");
        assert_eq!(
            opts.iter().find(|o| o[key] == "mode").unwrap()["currentValue"],
            json!("read-only")
        );

        drop(read);
        let _ = write.shutdown().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
        mounted.dispose().await.unwrap();
        root.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn set_fast_unchanged_updates_local_state_without_overwriting_newer_event() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = std::fs::canonicalize(home.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let (hold_update_seen_tx, hold_update_seen_rx) = oneshot::channel::<()>();
    let (release_update_tx, release_update_rx) = oneshot::channel::<()>();
    let (push_newer_tx, push_newer_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":[
            "session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.input.acrossBranches","session.methods","session.model.get","session.model.preview","session.model.update","session.stop","session.stop.submissionId","session.stop.turnId","session.submit","session.submit.requireDefault","session.turn.get","session.approval.turn","session.tool.live","session.additionalDirectories","session.collaboration.cancel.appendReportFor","session.collaboration.cancel.requestEventId","provider.models.query"
        ]}})).await;
        let fast_snap = tier_snapshot(
            "fixture",
            "fast-model",
            Value::Null,
            json!({"supported":true,"options":["default","priority"]}),
        );
        let mut update_calls = 0usize;
        let mut hold_update_seen_tx = Some(hold_update_seen_tx);
        let mut release_update_rx = Some(release_update_rx);
        let mut push_newer_rx = Some(push_newer_rx);
        let mut held_update_id: Option<Value> = None;
        loop {
            let request = tokio::select! {
                Ok(()) = async {
                    match push_newer_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                } => {
                    push_newer_rx = None;
                    send(&mut write, json!({"jsonrpc":"2.0","method":"session.event","params":{"sessionId":"session","branchId":"main","event":{"id":"cfg-8","sequence":8,"create_at":1,"type":"context","name":"configured","data":{"provider_id":"fixture","model_id":"fast-model","capability_snapshot":fast_snap,"model_preferences":{"serviceTier":"priority"}}}}})).await;
                    continue;
                }
                Ok(()) = async {
                    match release_update_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                } => {
                    release_update_rx = None;
                    let id = held_update_id.take().unwrap();
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"fast-model"},"outcome":"unchanged"}})).await;
                    continue;
                }
                req = read_frame(&mut read) => match req {
                    Some(req) => req,
                    None => break,
                }
            };
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                        {"providerId":"fixture","model":{"id":"fast-model","name":"Fast"}}
                    ],"next":null}}),
                    )
                    .await;
                }
                "session.create" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"session"}}),
                    )
                    .await;
                }
                "session.attach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":5,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"modelPreferences":{"serviceTier":"priority"},"defaultBranch":{"branchId":"main","sequence":5}}})).await;
                }
                "session.branches" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":5}]}})).await;
                }
                "session.history" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":5,"nextBefore":null,"nextAfter":5}})).await;
                }
                "session.methods" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "session.turn.get" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":5,"turn":null,"output":null}})).await;
                }
                "session.model.update" => {
                    update_calls += 1;
                    if update_calls == 1 {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"fast-model"},"outcome":"unchanged"}})).await;
                    } else {
                        held_update_id = Some(id);
                        if let Some(tx) = hold_update_seen_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                "session.model.get" => {
                    panic!(
                        "unchanged preference update must not call session.model.get: {request}"
                    );
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
    });

    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway.protocols(dim_acp::Protocols::Auto));
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"test","version":"1"}}}),
    )
    .await;
    assert_eq!(
        reply(&mut read, 1).await["result"]["protocolVersion"],
        json!(2)
    );

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd}}),
    )
    .await;
    let created = reply(&mut read, 2).await;
    let fast_val = |frame: &Value| {
        frame
            .pointer("/result/configOptions")
            .or_else(|| frame.pointer("/params/update/configOptions"))
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .find(|o| o["configId"] == "fast")
            .unwrap()["currentValue"]
            .clone()
    };
    assert_eq!(fast_val(&created), json!(true));

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"session","configId":"fast","type":"boolean","value":false}}),
    )
    .await;
    let off = reply(&mut read, 3).await;
    assert_eq!(fast_val(&off), json!(false), "{off}");

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"session","configId":"fast","type":"boolean","value":false}}),
    )
    .await;
    hold_update_seen_rx.await.unwrap();
    push_newer_tx.send(()).unwrap();
    let newer_update = config_update(&mut read).await;
    assert_eq!(fast_val(&newer_update), json!(true), "{newer_update}");
    release_update_tx.send(()).unwrap();
    let stale_reply = reply(&mut read, 4).await;
    assert_eq!(fast_val(&stale_reply), json!(true), "{stale_reply}");

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn v1_fast_only_config_works_without_expected_config_and_reports_native_error() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = std::fs::canonicalize(home.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.fork","session.history","session.history.latestTurn","session.input_lookup","session.list","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let fast_snap = tier_snapshot(
            "fixture",
            "fast-model",
            Value::Null,
            json!({"supported":true,"options":["default","priority"]}),
        );
        let mut forks = 0usize;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                        {"providerId":"fixture","model":{"id":"fast-model","name":"Fast"}}
                    ],"next":null}}),
                    )
                    .await;
                }
                "session.attach" => {
                    assert!(request["params"].get("expectedConfig").is_none());
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"modelPreferences":{"serviceTier":"priority"},"defaultBranch":{"branchId":"main","sequence":2}}})).await;
                }
                "session.branches" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                }
                "session.methods" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "session.model.get" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"configuration":{"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"modelPreferences":{"serviceTier":"priority"}}}})).await;
                }
                "session.turn.get" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                }
                "session.list" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[
                        {"sessionId":"fast-session","cwd":daemon_cwd,"createdAt":1,"updatedAt":1,"branches":{"defaultBranchId":"main","count":1}}
                    ]})).await;
                }
                "session.fork" => {
                    assert!(request["params"].get("expectedConfig").is_none());
                    forks += 1;
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":format!("fork-{forks}")}})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
        assert_eq!(forks, 1, "mismatched fast fork must not call session.fork");
    });

    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    assert!(reply(&mut read, 1).await["error"].is_null());

    for (id, method) in [
        (2, "session/load"),
        (3, "session/resume"),
        (4, "session/fork"),
    ] {
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":"fast-session","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}}}),
        )
        .await;
        let mismatch = reply(&mut read, id).await;
        assert_eq!(
            mismatch["error"]["code"],
            json!(-32602),
            "{method}: {mismatch}"
        );
        assert_eq!(
            mismatch["error"]["data"]["code"],
            json!("native_error"),
            "{method}: {mismatch}"
        );
        assert_eq!(
            mismatch["error"]["data"]["nativeAppError"],
            json!("session_config_mismatch"),
            "{method}: {mismatch}"
        );
    }

    for (id, method) in [
        (5, "session/load"),
        (6, "session/resume"),
        (7, "session/fork"),
    ] {
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":"fast-session","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":"on"}}}}}}),
        )
        .await;
        let ok = reply(&mut read, id).await;
        assert!(ok["error"].is_null(), "{method}: {ok}");
    }

    for (id, method) in [
        (8, "session/load"),
        (9, "session/resume"),
        (10, "session/fork"),
    ] {
        send(
            &mut write,
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":"fast-session","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"mode":"read-only","fast":true}}}}}}),
        )
        .await;
        let unsupported = reply(&mut read, id).await;
        assert_eq!(
            unsupported["error"]["data"]["code"],
            json!("unsupported_control"),
            "{method}: {unsupported}"
        );
    }

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn v1_reopen_with_fast_during_new_returns_busy_while_plain_reopen_coalesces() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = std::fs::canonicalize(home.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let (update_seen_tx, update_seen_rx) = oneshot::channel::<()>();
    let (release_update_tx, release_update_rx) = oneshot::channel::<()>();
    let (plain_history_seen_tx, plain_history_seen_rx) = oneshot::channel::<()>();
    let (release_plain_history_tx, release_plain_history_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.list","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let fast_snap = tier_snapshot(
            "fixture",
            "fast-model",
            Value::Null,
            json!({"supported":true,"options":["default","priority"]}),
        );
        let mut created_count = 0usize;
        let mut plain_attach_calls = 0usize;
        let mut update_seen_tx = Some(update_seen_tx);
        let mut release_update_rx = Some(release_update_rx);
        let mut held_update_id: Option<Value> = None;
        let mut plain_history_seen_tx = Some(plain_history_seen_tx);
        let mut release_plain_history_rx = Some(release_plain_history_rx);
        let mut held_plain_history_id: Option<Value> = None;
        loop {
            let request = tokio::select! {
                Ok(()) = async {
                    match release_update_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                } => {
                    release_update_rx = None;
                    let id = held_update_id.take().unwrap();
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"tier update failed"}})).await;
                    continue;
                }
                Ok(()) = async {
                    match release_plain_history_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                } => {
                    release_plain_history_rx = None;
                    let id = held_plain_history_id.take().unwrap();
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":1,"nextBefore":null,"nextAfter":1}})).await;
                    continue;
                }
                req = read_frame(&mut read) => match req {
                    Some(req) => req,
                    None => break,
                }
            };
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                            {"providerId":"fixture","model":{"id":"fast-model","name":"Fast"}}
                        ],"next":null}}),
                    )
                    .await;
                }
                "session.create" => {
                    created_count += 1;
                    let session_id = if created_count == 1 {
                        "fast-new"
                    } else {
                        "plain-new"
                    };
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":session_id}}),
                    )
                    .await;
                }
                "session.attach" => {
                    let session_id = request["params"]["sessionId"].as_str().unwrap();
                    if session_id == "plain-new" {
                        plain_attach_calls += 1;
                    }
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":1,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"fast-model"},"capabilitySnapshot":fast_snap,"modelPreferences":{"serviceTier":"priority"},"defaultBranch":{"branchId":"main","sequence":1}}})).await;
                }
                "session.branches" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":1}]}})).await;
                }
                "session.history" => {
                    let session_id = request["params"]["sessionId"].as_str().unwrap();
                    if session_id == "plain-new" && plain_history_seen_tx.is_some() {
                        held_plain_history_id = Some(id);
                        if let Some(tx) = plain_history_seen_tx.take() {
                            let _ = tx.send(());
                        }
                    } else {
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":1,"nextBefore":null,"nextAfter":1}})).await;
                    }
                }
                "session.methods" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "session.turn.get" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":1,"turn":null,"output":null}})).await;
                }
                "session.model.update" => {
                    assert_eq!(
                        request["params"].pointer("/modelPreferences/serviceTier"),
                        Some(&json!("default"))
                    );
                    held_update_id = Some(id);
                    if let Some(tx) = update_seen_tx.take() {
                        let _ = tx.send(());
                    }
                }
                "session.list" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":[
                        {"sessionId":"fast-new","cwd":daemon_cwd,"createdAt":1,"updatedAt":1,"branches":{"defaultBranchId":"main","count":1}},
                        {"sessionId":"plain-new","cwd":daemon_cwd,"createdAt":2,"updatedAt":2,"branches":{"defaultBranchId":"main","count":1}}
                    ]})).await;
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
        assert_eq!(
            plain_attach_calls, 1,
            "plain reopen without fast must coalesce with pending new session"
        );
    });

    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    assert!(reply(&mut read, 1).await["error"].is_null());

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}}}),
    )
    .await;
    update_seen_rx.await.unwrap();

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":3,"method":"session/load","params":{"sessionId":"fast-new","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}}}),
    )
    .await;
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":4,"method":"session/resume","params":{"sessionId":"fast-new","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}}}),
    )
    .await;
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":5,"method":"session/list","params":{}}),
    )
    .await;

    let load_busy = frame(&mut read).await;
    assert_eq!(load_busy["id"], json!(3), "expected load busy: {load_busy}");
    assert_eq!(load_busy["error"]["code"], json!(-32001), "{load_busy}");
    assert_eq!(
        load_busy["error"]["data"]["code"],
        json!("session_busy"),
        "{load_busy}"
    );
    let resume_busy = frame(&mut read).await;
    assert_eq!(
        resume_busy["id"],
        json!(4),
        "expected resume busy: {resume_busy}"
    );
    assert_eq!(resume_busy["error"]["code"], json!(-32001), "{resume_busy}");
    assert_eq!(
        resume_busy["error"]["data"]["code"],
        json!("session_busy"),
        "{resume_busy}"
    );
    assert!(reply(&mut read, 5).await["error"].is_null());

    release_update_tx.send(()).unwrap();
    let created = reply(&mut read, 2).await;
    assert_eq!(created["error"]["code"], json!(-32001), "{created}");
    assert_eq!(
        created["error"]["message"],
        json!("tier update failed"),
        "{created}"
    );
    assert_eq!(
        created["error"]["data"]["sessionId"],
        json!("fast-new"),
        "{created}"
    );
    let fast_val = |msg: &Value| {
        msg["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "fast")
            .unwrap()["currentValue"]
            .clone()
    };

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":6,"method":"session/resume","params":{"sessionId":"fast-new","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":false}}}}}}),
    )
    .await;
    let mismatch = reply(&mut read, 6).await;
    assert_eq!(mismatch["error"]["code"], json!(-32602), "{mismatch}");
    assert_eq!(
        mismatch["error"]["data"]["code"],
        json!("native_error"),
        "{mismatch}"
    );
    assert_eq!(
        mismatch["error"]["data"]["nativeAppError"],
        json!("session_config_mismatch"),
        "{mismatch}"
    );

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":7,"method":"session/resume","params":{"sessionId":"fast-new","cwd":cwd,"mcpServers":[],"_meta":{"lody":{"sessionConfig":{"version":1,"configOptionValues":{"fast":true}}}}}}),
    )
    .await;
    let matched = reply(&mut read, 7).await;
    assert!(matched["error"].is_null(), "{matched}");
    assert_eq!(fast_val(&matched), json!("on"), "{matched}");

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":8,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    plain_history_seen_rx.await.unwrap();

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":9,"method":"session/resume","params":{"sessionId":"plain-new","cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":10,"method":"session/list","params":{}}),
    )
    .await;
    let fence = frame(&mut read).await;
    assert_eq!(
        fence["id"],
        json!(10),
        "reopen without fast should coalesce instead of replying busy: {fence}"
    );
    assert!(fence["error"].is_null(), "{fence}");

    release_plain_history_tx.send(()).unwrap();
    let plain_new = reply(&mut read, 8).await;
    assert!(plain_new["error"].is_null(), "{plain_new}");
    let plain_resume = reply(&mut read, 9).await;
    assert!(plain_resume["error"].is_null(), "{plain_resume}");

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn v1_effort_unchanged_skips_model_get_and_allows_immediate_follow_up() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let endpoint = home.path().join("daemon.sock");
    let cwd = std::fs::canonicalize(home.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let daemon_cwd = cwd.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let hello = frame(&mut read).await;
        send(&mut write,json!({"jsonrpc":"2.0","id":hello["id"],"result":{"instanceId":"fixture","serverVersion":"fixture","protocolVersion":3,"daemonProfile":{"kind":"product"},"features":["session.create","session.attach","session.attach.expectedCwd","session.branches","session.detach","session.history","session.history.latestTurn","session.input_lookup","session.methods","session.model.get","session.model.update","session.stop","session.submit","session.turn.get","provider.models.query"]}})).await;
        let snap = capability_snapshot(
            "fixture",
            "reason-model",
            json!({"supported":true,"effortOptions":["low","medium","high"]}),
        );
        let mut current_effort: Option<String> = Some("high".to_owned());
        let mut allow_get = false;
        let mut unexpected_get_calls = 0usize;
        let mut adopted_get_calls = 0usize;
        while let Some(request) = read_frame(&mut read).await {
            let method = request["method"].as_str().unwrap_or_default().to_owned();
            let id = request["id"].clone();
            match method.as_str() {
                "provider.models.query" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"models":[
                            {"providerId":"fixture","model":{"id":"reason-model","name":"Reason"}}
                        ],"next":null}}),
                    )
                    .await;
                }
                "session.create" => {
                    send(
                        &mut write,
                        json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"effort-session"}}),
                    )
                    .await;
                }
                "session.attach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"sequence":2,"cwd":daemon_cwd,"model":{"providerId":"fixture","modelId":"reason-model"},"capabilitySnapshot":snap,"modelPreferences":{"reasoningEffort":"high"},"defaultBranch":{"branchId":"main","sequence":2}}})).await;
                }
                "session.branches" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"defaultBranchId":"main","branches":[{"branchId":"main","state":"open","head":2}]}})).await;
                }
                "session.history" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"events":[],"through":2,"nextBefore":null,"nextAfter":2}})).await;
                }
                "session.methods" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"methods":[{"name":"session.model.update","mutating":true}]}})).await;
                }
                "session.turn.get" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":2,"turn":null,"output":null}})).await;
                }
                "session.model.update" => {
                    let next = request["params"]
                        .pointer("/modelPreferences/reasoningEffort")
                        .and_then(Value::as_str)
                        .expect("reasoningEffort value")
                        .to_owned();
                    if current_effort.as_deref() == Some(next.as_str()) {
                        allow_get = false;
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"reason-model"},"outcome":"unchanged"}})).await;
                    } else if next == "medium" {
                        current_effort = Some(next);
                        allow_get = false;
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"reason-model"},"outcome":"unchanged"}})).await;
                    } else {
                        current_effort = Some(next);
                        allow_get = true;
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"model":{"providerId":"fixture","modelId":"reason-model"},"outcome":"adopted"}})).await;
                    }
                }
                "session.model.get" => {
                    if !allow_get {
                        unexpected_get_calls += 1;
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"unexpected session.model.get on unchanged"}})).await;
                    } else {
                        allow_get = false;
                        adopted_get_calls += 1;
                        let prefs = current_effort
                            .as_ref()
                            .map(|effort| json!({"reasoningEffort":effort}))
                            .unwrap_or(Value::Null);
                        send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{"branchId":"main","through":3,"configuration":{"model":{"providerId":"fixture","modelId":"reason-model"},"capabilitySnapshot":snap,"modelPreferences":prefs}}})).await;
                    }
                }
                "session.detach" => {
                    send(&mut write, json!({"jsonrpc":"2.0","id":id,"result":{}})).await;
                    break;
                }
                other => panic!("unexpected {other}: {request}"),
            }
        }
        assert_eq!(unexpected_get_calls, 0);
        assert_eq!(adopted_get_calls, 1);
    });

    let client = Client::connect(&ConnectionConfig {
        endpoint,
        server: Server {
            program: "unused".into(),
            embedded: false,
        },
        profile: Some(DaemonProfile::Product),
        client_kind: "other",
        client_name: "AcpGateway",
        protocol_version: 3,
    })
    .await
    .unwrap();
    let (peer, transport) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(transport);
    let (gateway, finished) = AcpGateway::new(
        client,
        Io {
            reader: Box::new(reader),
            writer: Box::new(writer),
        },
        None,
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let root = rutis::Ctx::root().unwrap();
    let mounted = root.plugin(gateway);
    (&mounted).await.unwrap();
    let (read, mut write) = tokio::io::split(peer);
    let mut read = BufReader::new(read);

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )
    .await;
    assert!(reply(&mut read, 1).await["error"].is_null());

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
    )
    .await;
    let created = reply(&mut read, 2).await;
    assert!(created["error"].is_null(), "{created}");
    let effort_val = |msg: &Value| {
        msg["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "effort")
            .unwrap()["currentValue"]
            .clone()
    };
    assert_eq!(effort_val(&created), json!("high"));

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":"effort-session","configId":"effort","value":"high"}}),
    )
    .await;
    let unchanged = reply(&mut read, 3).await;
    assert!(unchanged["error"].is_null(), "{unchanged}");
    assert_eq!(effort_val(&unchanged), json!("high"), "{unchanged}");

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":4,"method":"session/set_config_option","params":{"sessionId":"effort-session","configId":"effort","value":"low"}}),
    )
    .await;
    let lowered = reply(&mut read, 4).await;
    assert!(lowered["error"].is_null(), "{lowered}");
    assert_eq!(effort_val(&lowered), json!("low"), "{lowered}");

    send(
        &mut write,
        json!({"jsonrpc":"2.0","id":5,"method":"session/set_config_option","params":{"sessionId":"effort-session","configId":"effort","value":"medium"}}),
    )
    .await;
    let synced = reply(&mut read, 5).await;
    assert!(synced["error"].is_null(), "{synced}");
    assert_eq!(effort_val(&synced), json!("medium"), "{synced}");

    drop(read);
    let _ = write.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), finished).await;
    mounted.dispose().await.unwrap();
    root.shutdown().await.unwrap();
    server.await.unwrap();
}
