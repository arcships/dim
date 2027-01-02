use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

const BOTH: Daemon = Daemon::ExecOutput(&[LOOKUP, OUTPUT]);
const LOOKUP: &str = "session.exec.foreground";
const OUTPUT: &str = "session.exec.output";

async fn session(v2: bool, daemon: Daemon) -> (Harness, Controls) {
    let (mut h, mut c) = if v2 {
        initialized_with(daemon).await
    } else {
        let (mut h, c) = start(daemon).await;
        h.initialize(1, json!({"protocolVersion":1,"clientCapabilities":{}}))
            .await;
        (h, c)
    };
    h.request(2, "session/new", json!({"cwd":"/tmp","mcpServers":[]}))
        .await;
    c.answer("session.create", json!({"sessionId":"session"}))
        .await;
    if v2 {
        c.attach("main").await
    } else {
        v1_attach(&mut c, 8, false, &[]).await
    }
    assert_eq!(h.reply(2).await["result"]["sessionId"], "session");
    (h, c)
}

async fn tick() {
    tokio::time::advance(Duration::from_secs(1)).await;
}

async fn discover(c: &mut Controls) -> Value {
    let lookup = c.call(LOOKUP).await;
    assert_eq!(
        lookup["params"],
        json!({"sessionId":"session","branchId":"main"})
    );
    c.ok(
        &lookup,
        json!({"tasks":[{"requestId":"request","callId":"a","taskId":"task"},
        {"requestId":"other","callId":"hidden","taskId":"hidden"}]}),
    );
    let read = c.call(OUTPUT).await;
    assert_eq!(
        read["params"],
        json!({"sessionId":"session","branchId":"main","taskId":"task"})
    );
    read
}

fn finished(seq: u64) -> Value {
    step(
        seq,
        "tool-result",
        json!({"results":[{"call_id":"a","result":{"content":"done",
        "effects":[{"kind":"commandRun","command":"build","exitCode":7}]}}]}),
    )
}

fn handoff(seq: u64) -> Value {
    json!({"sequence":seq,"create_at":1,"type":"exec","name":"started","data":{
        "turn_id":"turn","request_id":"request","call_id":"a","task_id":"task","description":"build","output_path":""}})
}

fn ended(seq: u64) -> Value {
    json!({"sequence":seq,"create_at":1,"type":"exec","name":"ended","data":{
        "task_id":"task","status":"failed","result":{"content":"stopped",
        "structuredContent":{"taskId":"task","preview":"last","signal":"SIGTERM"}}}})
}

fn anchor(card: &Value, id: &Value) {
    assert_eq!(
        card["content"].as_array().unwrap().last().unwrap(),
        &json!({"type":"terminal","terminalId":id})
    );
}

async fn first_output(h: &mut Harness, c: &mut Controls) -> Value {
    let read = discover(c).await;
    c.ok(&read, json!({"text":"one"}));
    let terminal = update(h, "terminal_update").await;
    assert_eq!(terminal["command"], "build");
    assert_eq!(terminal["output"]["data"], STANDARD.encode("one"));
    assert!(terminal.get("capabilities").is_none());
    let id = &terminal["terminalId"];
    assert!(id.is_string());
    anchor(&update(h, "tool_call_update").await, id);
    id.clone()
}

#[tokio::test]
async fn foreground_chunks_reset_on_rewrites_and_exit_before_the_card_and_idle() {
    let (mut h, mut c) = session(true, BOTH).await;
    let card = open_command(&mut h, &c).await;
    tokio::time::pause();
    tick().await;
    let id = first_output(&mut h, &mut c).await;
    tick().await;
    c.answer(OUTPUT, json!({"text":"one"})).await;
    tick().await;
    c.answer(OUTPUT, json!({"text":"one two"})).await;
    let chunk = update(&mut h, "terminal_output_chunk").await;
    assert_eq!(chunk["data"], STANDARD.encode(" two"));
    assert_eq!(chunk["terminalId"], id);
    tick().await;
    c.answer(OUTPUT, json!({"text":"two three"})).await;
    let reset = update(&mut h, "terminal_update").await;
    assert_eq!(reset["output"]["data"], STANDARD.encode("two three"));
    for reason in ["service_reloading", "session_closed"] {
        tick().await;
        let read = c.call(OUTPUT).await;
        c.reject(&read, reason);
    }
    tick().await;
    c.answer(OUTPUT, json!({"text":"two three four"})).await;
    assert_eq!(
        update(&mut h, "terminal_update").await["output"]["data"],
        STANDARD.encode("two three four")
    );
    tick().await;
    c.answer(OUTPUT, json!({"text":format!("界{}","x".repeat(16383))}))
        .await;
    assert_eq!(
        update(&mut h, "terminal_update").await["output"]["data"],
        STANDARD.encode("x".repeat(16383))
    );
    tick().await;
    let late = c.call(OUTPUT).await;
    c.event("main", finished(11));
    c.ok(&late, json!({"text":"late"}));
    c.event("main", turn("turn", 12, Some("done")));
    let exit = update(&mut h, "terminal_update").await;
    assert_eq!(exit["exitStatus"], json!({"exitCode":7}));
    assert_eq!(exit["terminalId"], id);
    let result = update(&mut h, "tool_call_update").await;
    assert_eq!(result["toolCallId"], card);
    assert_eq!(result["content"][0]["content"]["text"], "done");
    anchor(&result, &id);
    assert_eq!(update(&mut h, "state_update").await["state"], "idle");
    h.finish().await;
}

#[tokio::test]
async fn background_announces_one_terminal_and_finishes_it_before_removal() {
    for silent in [false, true] {
        let (mut h, mut c) = session(true, BOTH).await;
        let card = open_command(&mut h, &c).await;
        tokio::time::pause();
        tick().await;
        let first = if silent {
            let read = discover(&mut c).await;
            c.ok(&read, json!({"text":""}));
            None
        } else {
            Some(first_output(&mut h, &mut c).await)
        };
        c.event("main", handoff(11));
        let id = match first {
            Some(id) => id,
            None => update(&mut h, "terminal_update").await["terminalId"].clone(),
        };
        let running = update(&mut h, "tool_call_update").await;
        assert_eq!(running["status"], "in_progress");
        if silent {
            anchor(&running, &id);
        }
        let list = json!([{"type":"terminal","terminalId":id}]);
        assert_eq!(update(&mut h, "state_update").await["background"], list);
        c.event("main", finished(12));
        let detached = update(&mut h, "tool_call_update").await;
        anchor(&detached, &id);
        assert_eq!(detached["content"][0]["content"]["text"], "done");
        c.event("main", turn("turn", 13, Some("done")));
        assert_eq!(update(&mut h, "state_update").await["background"], list);
        tick().await;
        c.answer(OUTPUT, json!({"text":"more"})).await;
        assert_eq!(update(&mut h, "terminal_update").await["terminalId"], id);
        c.event("main", ended(14));
        assert_eq!(
            update(&mut h, "terminal_update").await["output"]["data"],
            STANDARD.encode("last")
        );
        assert_eq!(
            update(&mut h, "terminal_update").await["exitStatus"],
            json!({"signal":"SIGTERM"})
        );
        let result = update(&mut h, "tool_call_update").await;
        assert_eq!(result["toolCallId"], card);
        assert_eq!(result["status"], "failed");
        anchor(&result, &id);
        assert_eq!(
            update(&mut h, "state_update").await["background"],
            json!([])
        );
        h.finish().await;
        tokio::time::resume();
    }
}

async fn wire_frame(h: &mut Harness) -> String {
    let mut line = String::new();
    let len = timeout_at(h.deadline, h.peer.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(len > 0);
    line
}

#[tokio::test]
async fn legacy_servers_keep_the_original_background_cards_in_both_versions() {
    for v2 in [true, false] {
        let mut expected = None;
        for daemon in [
            Daemon::Script,
            Daemon::ExecOutput(&[OUTPUT]),
            Daemon::ExecOutput(&[LOOKUP]),
        ] {
            let (mut h, mut c) = session(v2, daemon).await;
            c.event("main", turn("turn", 9, None));
            if v2 {
                h.state("running").await;
            }
            c.event("main", command_call());
            c.event("main", handoff(11));
            c.event("main", finished(12));
            let mut frames = Vec::new();
            for _ in 0..if v2 { 4 } else { 3 } {
                frames.push(wire_frame(&mut h).await);
            }
            if v2 {
                let list: Value = serde_json::from_str(&frames[2]).unwrap();
                assert_eq!(
                    list["params"]["update"]["background"][0]["type"],
                    "tool_call"
                );
            }
            tokio::time::pause();
            tick().await;
            h.barrier(&mut c, 3).await;
            c.event("main", ended(13));
            frames.push(wire_frame(&mut h).await);
            if v2 {
                frames.push(wire_frame(&mut h).await);
            }
            assert_eq!(&frames, expected.get_or_insert(frames.clone()));
            h.finish().await;
            tokio::time::resume();
        }
    }
}

#[tokio::test]
async fn legacy_gateways_and_fast_results_keep_the_same_wire_updates() {
    for v2 in [true, false] {
        let mut expected = None;
        for daemon in [
            Daemon::Script,
            Daemon::ExecOutput(&[OUTPUT]),
            Daemon::ExecOutput(&[LOOKUP]),
            BOTH,
        ] {
            let (mut h, mut c) = session(v2, daemon).await;
            c.event("main", turn("turn", 9, None));
            if v2 {
                h.state("running").await;
            }
            c.event("main", command_call());
            let call = wire_frame(&mut h).await;
            tokio::time::pause();
            tick().await;
            let late = if daemon == BOTH {
                Some(discover(&mut c).await)
            } else {
                None
            };
            c.event("main", finished(11));
            let result = wire_frame(&mut h).await;
            if let Some(read) = late {
                c.ok(&read, json!({"text":"late"}));
            }
            tick().await;
            h.request(3, "session/list", json!({})).await;
            c.answer("session.list", json!([])).await;
            assert_eq!(h.frame().await["id"], 3);
            let frames = (call, result);
            assert_eq!(&frames, expected.get_or_insert(frames.clone()));
            h.finish().await;
            tokio::time::resume();
        }
    }
}

#[tokio::test]
async fn v1_execute_replaces_only_the_preview_with_the_original_result() {
    let (mut h, mut c) = session(false, BOTH).await;
    c.event("main", turn("turn", 9, None));
    let mut call = command_call();
    call["data"]["calls"][0]["name"] = json!("execute");
    c.event("main", call);
    let card = update(&mut h, "tool_call").await;
    tokio::time::pause();
    tick().await;
    let read = discover(&mut c).await;
    c.ok(&read, json!({"text":format!("界{}","x".repeat(2047))}));
    let preview = update(&mut h, "tool_call_update").await;
    assert_eq!(preview["toolCallId"], card["toolCallId"]);
    assert_eq!(preview["content"][0]["content"]["text"], "x".repeat(2047));
    tick().await;
    c.answer(OUTPUT, json!({"text":"x".repeat(2047)})).await;
    for reason in ["service_reloading", "session_closed"] {
        tick().await;
        let read = c.call(OUTPUT).await;
        c.reject(&read, reason);
    }
    tick().await;
    c.answer(OUTPUT, json!({"text":"next"})).await;
    assert_eq!(
        update(&mut h, "tool_call_update").await["content"][0]["content"]["text"],
        "next"
    );
    c.event("main", finished(11));
    let end = update(&mut h, "tool_call_update").await;
    assert_eq!(end["status"], "completed");
    assert_eq!(
        end["content"],
        json!([{"type":"content","content":{"type":"text","text":"done"}}])
    );
    h.finish().await;
}

#[tokio::test]
async fn replay_pauses_reads_and_restores_the_running_terminal_and_recorded_exit() {
    let (mut h, mut c) = session(true, BOTH).await;
    open_command(&mut h, &c).await;
    tokio::time::pause();
    tick().await;
    let id = first_output(&mut h, &mut c).await;
    tick().await;
    let stale = c.call(OUTPUT).await;
    let first = begin(&mut h, &mut c, 3).await;
    c.ok(&stale, json!({"text":"one stale"}));
    tick().await;
    h.request(4, "session/list", json!({})).await;
    c.answer("session.list", json!([])).await;
    assert_eq!(h.frame().await["id"], 4);
    let mut history = vec![
        turn("turn", 9, None),
        command_call(),
        handoff(11),
        finished(12),
        turn("turn", 13, Some("done")),
    ];
    c.ok(&first, page(13, json!(history)));
    c.directory("main").await;
    let terminal = update(&mut h, "terminal_update").await;
    assert_eq!(terminal["terminalId"], id);
    anchor(&update(&mut h, "tool_call_update").await, &id);
    update(&mut h, "replay_complete").await;
    let list = json!([{"type":"terminal","terminalId":id}]);
    assert_eq!(h.state("running").await["background"], list);
    assert_eq!(h.state("idle").await["background"], list);
    assert_eq!(h.frame().await["id"], 3);
    tick().await;
    c.answer(OUTPUT, json!({"text":"one fresh"})).await;
    let reset = update(&mut h, "terminal_update").await;
    assert_eq!(reset["terminalId"], id);
    assert_eq!(reset["output"]["data"], STANDARD.encode("one fresh"));
    let first = begin(&mut h, &mut c, 5).await;
    history.push(ended(14));
    c.ok(&first, page(14, json!(history)));
    c.directory("main").await;
    assert_eq!(update(&mut h, "terminal_update").await["terminalId"], id);
    assert_eq!(
        update(&mut h, "terminal_update").await["output"]["data"],
        STANDARD.encode("last")
    );
    assert_eq!(
        update(&mut h, "terminal_update").await["exitStatus"],
        json!({"signal":"SIGTERM"})
    );
    anchor(&update(&mut h, "tool_call_update").await, &id);
    update(&mut h, "replay_complete").await;
    assert_eq!(h.state("idle").await["background"], json!([]));
    assert_eq!(h.frame().await["id"], 5);
    h.finish().await;
}

#[tokio::test]
async fn reconnection_resets_the_baseline_and_checks_the_replacement_server() {
    for instance in ["fixture", "legacy"] {
        let (mut h, mut c) = session(true, BOTH).await;
        open_command(&mut h, &c).await;
        tokio::time::pause();
        tick().await;
        let id = first_output(&mut h, &mut c).await;
        let gap = reconnect_read(&mut c, instance, 10).await;
        assert_eq!(gap["params"]["after"], 10);
        mark_history_end("session");
        c.ok(&gap, page(10, json!([])));
        h.updates_before_history_end().await;
        h.barrier(&mut c, 3).await;
        tick().await;
        if instance == "fixture" {
            let read = discover(&mut c).await;
            c.ok(&read, json!({"text":"one more"}));
            let reset = update(&mut h, "terminal_update").await;
            assert_eq!(reset["terminalId"], id);
            assert_eq!(reset["output"]["data"], STANDARD.encode("one more"));
        } else {
            h.barrier(&mut c, 4).await;
        }
        c.event("main", turn("turn", 11, Some("cancelled")));
        let exit = update(&mut h, "terminal_update").await;
        assert_eq!(exit["terminalId"], id);
        assert_eq!(exit["exitStatus"], json!({}));
        assert_eq!(
            update(&mut h, "tool_call_update").await["status"],
            "cancelled"
        );
        assert_eq!(update(&mut h, "state_update").await["state"], "idle");
        h.finish().await;
        tokio::time::resume();
    }
}

#[tokio::test]
async fn a_branch_switch_discards_an_outstanding_read_even_for_the_same_call() {
    let (mut h, mut c) = session(true, BOTH).await;
    open_command(&mut h, &c).await;
    tokio::time::pause();
    tick().await;
    let stale = discover(&mut c).await;
    c.event("main", changed("child", 11));
    c.switched("child").await;
    h.state("idle").await;
    reload_warning(&mut h).await;
    c.ok(&stale, json!({"text":"old"}));
    c.event("child", turn("turn", 9, None));
    assert_eq!(update(&mut h, "state_update").await["state"], "running");
    c.event("child", command_call());
    let card = update(&mut h, "tool_call_update").await;
    tick().await;
    let lookup = c.call(LOOKUP).await;
    assert_eq!(lookup["params"]["branchId"], "child");
    c.ok(
        &lookup,
        json!({"tasks":[{"requestId":"request","callId":"a","taskId":"task"}]}),
    );
    let read = c.call(OUTPUT).await;
    assert_eq!(read["params"]["branchId"], "child");
    c.ok(&read, json!({"text":"new"}));
    let reset = update(&mut h, "terminal_update").await;
    assert_eq!(reset["output"]["data"], STANDARD.encode("new"));
    assert_eq!(
        update(&mut h, "tool_call_update").await["toolCallId"],
        card["toolCallId"]
    );
    h.finish().await;
}

#[tokio::test]
async fn stalled_reads_leave_room_for_results_and_another_connection() {
    let (mut slow, mut a) = session(true, BOTH).await;
    let (mut fast, mut b) = session(true, BOTH).await;
    a.event("main", turn("turn", 9, None));
    slow.state("running").await;
    let calls = (0..4)
        .map(|i| json!({"id":i.to_string(),"name":"exec","input":{"command":"build"}}))
        .collect::<Vec<_>>();
    a.event("main", step(10, "tool-call", json!({"calls":calls})));
    for _ in 0..4 {
        update(&mut slow, "tool_call_update").await;
    }
    open_command(&mut fast, &b).await;
    tokio::time::pause();
    tick().await;
    let tasks = (0..4)
        .map(|i| json!({"requestId":"request","callId":i.to_string(),"taskId":format!("task-{i}")}))
        .collect::<Vec<_>>();
    a.answer(LOOKUP, json!({"tasks":tasks})).await;
    let mut blocked = Vec::new();
    for _ in 0..4 {
        blocked.push(a.call(OUTPUT).await);
    }
    let id = first_output(&mut fast, &mut b).await;
    tick().await;
    b.answer(OUTPUT, json!({"text":"one two"})).await;
    assert_eq!(
        update(&mut fast, "terminal_output_chunk").await["terminalId"],
        id
    );
    slow.request(3, "session/list", json!({})).await;
    a.answer("session.list", json!([])).await;
    assert_eq!(slow.frame().await["id"], 3);
    let results = (0..4)
        .map(|i| json!({"call_id":i.to_string(),"result":{"content":"done"}}))
        .collect::<Vec<_>>();
    a.event("main", step(11, "tool-result", json!({"results":results})));
    for _ in 0..4 {
        assert_eq!(
            update(&mut slow, "tool_call_update").await["status"],
            "completed"
        );
    }
    a.event(
        "main",
        step(
            12,
            "tool-call",
            json!({"calls":[{"id":"next","name":"exec","input":{"command":"build"}}]}),
        ),
    );
    let next_card = update(&mut slow, "tool_call_update").await["toolCallId"].clone();
    tick().await;
    a.answer(
        LOOKUP,
        json!({"tasks":[{"requestId":"request","callId":"next","taskId":"task-next"}]}),
    )
    .await;
    let read = a.call(OUTPUT).await;
    assert_eq!(read["params"]["taskId"], "task-next");
    a.ok(&read, json!({"text":"recovered"}));
    let terminal = update(&mut slow, "terminal_update").await;
    assert_eq!(terminal["output"]["data"], STANDARD.encode("recovered"));
    let updated = update(&mut slow, "tool_call_update").await;
    assert_eq!(updated["toolCallId"], next_card);
    anchor(&updated, &terminal["terminalId"]);
    for read in blocked {
        a.ok(&read, json!({"text":"stale"}));
    }
    slow.finish().await;
    fast.finish().await;
}

async fn block_writer(h: &mut Harness, c: &Controls, sequence: u64) {
    c.event("main", delta(sequence, "text", &"x".repeat(128 * 1024)));
    let bytes = timeout_at(h.deadline, h.peer.fill_buf())
        .await
        .unwrap()
        .unwrap();
    assert!(!bytes.contains(&b'\n'));
}

#[tokio::test]
async fn a_backlogged_writer_skips_previews_and_recovers_with_a_snapshot() {
    let (mut h, mut c) = session(true, BOTH).await;
    open_command(&mut h, &c).await;
    tokio::time::pause();
    tick().await;
    let id = first_output(&mut h, &mut c).await;
    block_writer(&mut h, &c, 11).await;
    tick().await;
    c.answer(OUTPUT, json!({"text":"one missed"})).await;
    c.frames.send(Value::Null).unwrap();
    assert_eq!(c.next_method().await, "read");
    h.request(3, "session/list", json!({})).await;
    c.answer("session.list", json!([])).await;
    tick().await;
    let read = c.call(OUTPUT).await;
    update(&mut h, "agent_message_chunk").await;
    assert_eq!(h.frame().await["id"], 3);
    c.ok(&read, json!({"text":"one recovered"}));
    let reset = update(&mut h, "terminal_update").await;
    assert_eq!(reset["terminalId"], id);
    assert_eq!(reset["output"]["data"], STANDARD.encode("one recovered"));
    block_writer(&mut h, &c, 12).await;
    tick().await;
    c.answer(OUTPUT, json!({"text":"one recovered missed"}))
        .await;
    c.event("main", finished(13));
    c.frames.send(Value::Null).unwrap();
    assert_eq!(c.next_method().await, "read");
    update(&mut h, "agent_message_chunk").await;
    assert_eq!(
        update(&mut h, "terminal_update").await["exitStatus"],
        json!({"exitCode":7})
    );
    assert_eq!(
        update(&mut h, "tool_call_update").await["status"],
        "completed"
    );
    h.finish().await;
}

#[tokio::test]
async fn approval_pauses_discovery_and_a_batch_shares_one_lookup_and_bounded_reads() {
    let (mut h, mut c) = session(true, BOTH).await;
    open_command(&mut h, &c).await;
    c.frames
        .send(
            json!({"jsonrpc":"2.0","method":"approval.request","params":{
                "sessionId":"session","branchId":"main","requestId":"approval",
                "source":{"kind":"tool","turn_id":"turn","request_id":"request","call_id":"a"},
                "call":{"name":"exec","input":{"command":"build"}},"reason":"Approval required"
            }}),
        )
        .unwrap();
    let mut blocked = false;
    let mut prompt = false;
    while !blocked || !prompt {
        let frame = h.frame().await;
        blocked |= frame["params"]["update"]["state"] == "requires_action";
        prompt |= frame["method"] == "session/request_permission";
    }
    tokio::time::pause();
    tick().await;
    h.barrier(&mut c, 3).await;
    c.frames
        .send(
            json!({"jsonrpc":"2.0","method":"approval.resolved","params":{
                "sessionId":"session","branchId":"main","requestId":"approval","decision":"deny"
            }}),
        )
        .unwrap();
    c.event(
        "main",
        step(
            11,
            "tool-result",
            json!({"results":[{"call_id":"a","result":{"content":"denied","isError":true}}]}),
        ),
    );
    let mut withdrawn = false;
    let mut denied = false;
    while !withdrawn || !denied {
        let frame = h.frame().await;
        withdrawn |= frame["method"] == "$/cancel_request";
        denied |= frame["params"]["update"]["status"] == "failed";
    }
    tick().await;
    h.barrier(&mut c, 5).await;

    let calls = (0..18)
        .map(|i| json!({"id":i.to_string(),"name":"execute","input":{"command":"run"}}))
        .collect::<Vec<_>>();
    c.event("main", step(12, "tool-call", json!({"calls":calls})));
    for _ in 0..18 {
        update(&mut h, "tool_call_update").await;
    }
    tick().await;
    let tasks = (0..18)
        .map(|i| json!({"requestId":"request","callId":i.to_string(),"taskId":format!("task-{i}")}))
        .collect::<Vec<_>>();
    c.answer(LOOKUP, json!({"tasks":tasks})).await;
    let mut reads = Vec::new();
    for _ in 0..16 {
        reads.push(c.call(OUTPUT).await);
    }
    tick().await;
    h.barrier(&mut c, 6).await;
    for i in 0..2 {
        c.ok(&reads[i], json!({"text":""}));
        reads.push(c.call(OUTPUT).await);
    }
    let ids = reads
        .iter()
        .map(|read| read["params"]["taskId"].as_str().unwrap())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 18);
    h.finish().await;
}

async fn drain_updates(h: &mut Harness, c: &mut Controls) -> Vec<Value> {
    h.request(90, "session/list", json!({})).await;
    c.answer("session.list", json!([])).await;
    let mut updates = Vec::new();
    loop {
        let frame = h.frame().await;
        if frame["id"] == 90 {
            return updates;
        }
        assert_eq!(frame["method"], "session/update", "{frame}");
        updates.push(frame["params"]["update"].clone());
    }
}

#[tokio::test]
async fn returning_after_an_older_exit_closes_the_terminal_and_removes_it() {
    for capable in [true, false] {
        let daemon = if capable {
            Daemon::ExecOutput(&[LOOKUP, OUTPUT, "session.exec.pending"])
        } else {
            Daemon::ExecOutput(&[OUTPUT, "session.exec.pending"])
        };
        let (mut h, mut c) = initialized_with(daemon).await;
        h.request(2, "session/new", json!({"cwd":"/tmp","mcpServers":[]}))
            .await;
        c.answer("session.create", json!({"sessionId":"session"}))
            .await;
        c.answer(
            "session.attach",
            json!({"sequence":8,"model":{"providerId":"test","modelId":"model"}}),
        )
        .await;
        c.directory("main").await;
        let read = c.call("session.history").await;
        c.ok(&read, page(8, json!([])));
        c.answer(
            "session.exec.pending",
            json!({"branchId":"main","through":8,"tasks":[]}),
        )
        .await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":8,"turn":null,"output":null}),
        )
        .await;
        assert_eq!(h.reply(2).await["result"]["sessionId"], "session");
        let card = open_command(&mut h, &c).await;
        c.event("main", handoff(11));
        let id = if capable {
            let id = update(&mut h, "terminal_update").await["terminalId"].clone();
            anchor(&update(&mut h, "tool_call_update").await, &id);
            assert_eq!(
                update(&mut h, "state_update").await["background"],
                json!([{"type":"terminal","terminalId":id}])
            );
            Some(id)
        } else {
            update(&mut h, "tool_call_update").await;
            assert_eq!(
                update(&mut h, "state_update").await["background"],
                json!([{"type":"tool_call","toolCallId":card}])
            );
            None
        };
        c.event("main", finished(12));
        update(&mut h, "tool_call_update").await;
        c.event("main", turn("turn", 13, Some("done")));
        update(&mut h, "state_update").await;

        c.frames.send(json!("fixture")).unwrap();
        assert_eq!(c.next_method().await, "reconnected");
        c.answer("session.attach", json!({"sequence":18})).await;
        c.directory("child").await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"child","through":5,"turn":null}),
        )
        .await;
        c.answer("session.history", page(5, json!([]))).await;
        c.answer(
            "session.exec.pending",
            json!({"branchId":"child","through":5,"tasks":[]}),
        )
        .await;
        c.directory("child").await;
        update(&mut h, "session_info_update").await;
        reload_warning(&mut h).await;

        c.event("main", changed("main", 18));
        let read = c.call("session.turn.get").await;
        assert_eq!(read["params"]["branchId"], "main");
        c.ok(
            &read,
            json!({"branchId":"main","through":18,"turn":{"turnId":"later","sequence":18,"ended":true}}),
        );
        let latest = c.call("session.history").await;
        assert_eq!(
            latest["params"],
            json!({"sessionId":"session","branchId":"main","latestTurn":true,"limit":1,"through":18})
        );
        c.ok(
            &latest,
            json!({"turnStart":16,"through":18,"events":[],"nextAfter":18,"done":false}),
        );
        let scan = c.call("session.history").await;
        assert_eq!(
            scan["params"],
            json!({"sessionId":"session","branchId":"main","after":16,"through":18})
        );
        c.ok(
            &scan,
            page(
                18,
                json!([turn("later", 17, None), turn("later", 18, Some("done"))]),
            ),
        );
        c.answer(
            "session.exec.pending",
            json!({"branchId":"main","through":18,"tasks":[]}),
        )
        .await;
        c.directory("main").await;

        let settled = drain_updates(&mut h, &mut c).await;
        if let Some(id) = &id {
            assert_eq!(settled.len(), 2, "{settled:?}");
            assert_eq!(settled[0]["sessionUpdate"], "terminal_update");
            assert_eq!(settled[0]["terminalId"], *id);
            assert_eq!(settled[0]["exitStatus"], json!({}));
            assert!(settled[0].get("command").is_none());
            assert_eq!(settled[1]["sessionUpdate"], "state_update");
            assert_eq!(settled[1]["state"], "idle");
            assert_eq!(settled[1]["background"], json!([]));
        } else {
            assert_eq!(settled.len(), 1, "{settled:?}");
            assert_eq!(settled[0]["sessionUpdate"], "state_update");
            assert_eq!(settled[0]["state"], "idle");
            assert_eq!(settled[0]["background"], json!([]));
        }

        c.event("main", turn("next", 19, None));
        let running = update(&mut h, "state_update").await;
        assert_eq!(running["state"], "running");
        assert_eq!(running["background"], json!([]));
        c.event("main", turn("next", 20, Some("done")));
        let idle = update(&mut h, "state_update").await;
        assert_eq!(idle["state"], "idle");
        assert_eq!(idle["background"], json!([]));

        c.event("main", ended(21));
        let late = drain_updates(&mut h, &mut c).await;
        if let Some(id) = &id {
            assert_eq!(late.len(), 3, "{late:?}");
            assert_eq!(late[0]["sessionUpdate"], "terminal_update");
            assert_eq!(late[0]["terminalId"], *id);
            assert!(late[0].get("command").is_none());
            assert_eq!(late[0]["output"]["data"], STANDARD.encode("last"));
            assert_eq!(late[1]["sessionUpdate"], "terminal_update");
            assert_eq!(late[1]["terminalId"], *id);
            assert!(late[1].get("command").is_none());
            assert_eq!(late[1]["exitStatus"], json!({"signal":"SIGTERM"}));
            assert_eq!(late[2]["sessionUpdate"], "tool_call_update");
            assert_eq!(late[2]["toolCallId"], card);
            assert_eq!(late[2]["status"], "failed");
            assert_eq!(late[2]["content"][0]["content"]["text"], "stopped");
            anchor(&late[2], id);
        } else {
            assert_eq!(late.len(), 1, "{late:?}");
            assert_eq!(late[0]["sessionUpdate"], "tool_call_update");
            assert_eq!(late[0]["toolCallId"], card);
            assert_eq!(late[0]["status"], "failed");
            assert_eq!(
                late[0]["content"],
                json!([{"type":"content","content":{"type":"text","text":"stopped"}}])
            );
        }
        h.finish().await;
    }
}

#[tokio::test]
async fn a_wait_call_keeps_the_background_terminal_listed() {
    let (mut h, mut c) = session(true, BOTH).await;
    open_command(&mut h, &c).await;
    c.event("main", handoff(11));
    let id = update(&mut h, "terminal_update").await["terminalId"].clone();
    anchor(&update(&mut h, "tool_call_update").await, &id);
    let list = json!([{"type":"terminal","terminalId":id}]);
    assert_eq!(update(&mut h, "state_update").await["background"], list);
    c.event("main", finished(12));
    anchor(&update(&mut h, "tool_call_update").await, &id);
    c.event(
        "main",
        step(
            13,
            "tool-use",
            json!({"call":{"id":"wait","name":"wait","input":{"taskId":"task"}}}),
        ),
    );
    let proposed = drain_updates(&mut h, &mut c).await;
    assert_eq!(proposed.len(), 1, "{proposed:?}");
    assert_eq!(proposed[0]["sessionUpdate"], "tool_call_update");
    assert_eq!(proposed[0]["name"], "wait");
    c.event("main", turn("turn", 14, Some("cancelled")));
    let cancelled = update(&mut h, "tool_call_update").await;
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(update(&mut h, "state_update").await["background"], list);
    h.finish().await;
}

#[tokio::test]
async fn a_large_command_omits_the_terminal_command_and_still_streams_output() {
    let (mut h, mut c) = session(true, BOTH).await;
    c.event("main", turn("turn", 9, None));
    h.state("running").await;
    let exact = "a".repeat(4 * 1024);
    let over = "b".repeat(4 * 1024 + 1);
    let huge = "c".repeat(70 * 1024);
    c.event(
        "main",
        step(
            10,
            "tool-call",
            json!({"calls":[
                {"id":"exact","name":"exec","input":{"command":exact}},
                {"id":"over","name":"exec","input":{"command":over}},
                {"id":"huge","name":"exec","input":{"command":huge}}
            ]}),
        ),
    );
    let mut cards = std::collections::HashMap::new();
    for _ in 0..3 {
        let card = update(&mut h, "tool_call_update").await;
        let len = card["rawInput"]["command"].as_str().unwrap().len();
        cards.insert(len, card["toolCallId"].clone());
    }
    assert_eq!(cards.len(), 3);
    tokio::time::pause();
    tick().await;
    c.answer(
        LOOKUP,
        json!({"tasks":[
            {"requestId":"request","callId":"exact","taskId":"task-exact"},
            {"requestId":"request","callId":"over","taskId":"task-over"},
            {"requestId":"request","callId":"huge","taskId":"task-huge"}
        ]}),
    )
    .await;
    let mut by_task = std::collections::HashMap::new();
    for _ in 0..3 {
        let read = c.call(OUTPUT).await;
        by_task.insert(read["params"]["taskId"].as_str().unwrap().to_owned(), read);
    }
    for (task, len, expect_command) in [
        ("task-exact", 4 * 1024, Some(exact.as_str())),
        ("task-over", 4 * 1024 + 1, None),
        ("task-huge", 70 * 1024, None),
    ] {
        c.ok(&by_task[task], json!({"text":"one"}));
        let terminal = update(&mut h, "terminal_update").await;
        assert_eq!(terminal["output"]["data"], STANDARD.encode("one"));
        assert_eq!(
            terminal.get("command").and_then(Value::as_str),
            expect_command
        );
        let linked = update(&mut h, "tool_call_update").await;
        assert_eq!(linked["toolCallId"], cards[&len]);
        anchor(&linked, &terminal["terminalId"]);
    }
    h.finish().await;
}

#[tokio::test]
async fn v1_handoff_keeps_the_background_card_and_its_original_completion() {
    let (mut h, mut c) = session(false, BOTH).await;
    c.event("main", turn("turn", 9, None));
    c.event("main", command_call());
    let parent = update(&mut h, "tool_call").await;
    tokio::time::pause();
    tick().await;
    let read = discover(&mut c).await;
    c.ok(&read, json!({"text":"before"}));
    assert_eq!(
        update(&mut h, "tool_call_update").await["toolCallId"],
        parent["toolCallId"]
    );
    c.event("main", handoff(11));
    let background = update(&mut h, "tool_call").await;
    c.event("main", finished(12));
    assert_eq!(
        update(&mut h, "tool_call_update").await["toolCallId"],
        parent["toolCallId"]
    );
    tick().await;
    c.answer(OUTPUT, json!({"text":"after"})).await;
    let preview = update(&mut h, "tool_call_update").await;
    assert_eq!(preview["toolCallId"], background["toolCallId"]);
    assert_eq!(preview["content"][0]["content"]["text"], "after");
    c.event("main", ended(13));
    let result = update(&mut h, "tool_call_update").await;
    assert_eq!(result["toolCallId"], background["toolCallId"]);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["content"][0]["content"]["text"], "stopped");
    h.finish().await;
}

#[tokio::test]
async fn a_cold_resume_announces_a_silent_background_terminal_before_the_first_state() {
    let (mut h, mut c) = initialized_with(Daemon::ExecOutput(&[
        LOOKUP,
        OUTPUT,
        "session.exec.pending",
    ]))
    .await;
    h.request(
        2,
        "session/resume",
        json!({"sessionId":"session","cwd":"/tmp"}),
    )
    .await;
    c.answer("session.attach", json!({"sequence":8})).await;
    c.directory("main").await;
    let read = c.call("session.turn.get").await;
    c.ok(
        &read,
        json!({"branchId":"main","through":8,"turn":{"turnId":"turn","sequence":8,"ended":true}}),
    );
    let scan = c.latest_turn_scan(&read, 8).await;
    c.ok(&scan, page(8, json!([])));
    c.answer("session.exec.pending", tasks("main", 8)).await;
    c.directory("main").await;
    let terminal = update(&mut h, "terminal_update").await;
    let id = &terminal["terminalId"];
    assert_eq!(terminal["command"], "blocked");
    anchor(&update(&mut h, "tool_call_update").await, id);
    assert_eq!(
        update(&mut h, "state_update").await["background"],
        json!([{"type":"terminal","terminalId":id}])
    );
    assert_eq!(h.frame().await["id"], 2);
    tokio::time::pause();
    tick().await;
    c.answer(OUTPUT, json!({"text":"after resume"})).await;
    assert_eq!(update(&mut h, "terminal_update").await["terminalId"], *id);
    h.finish().await;
}
