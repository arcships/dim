use super::*;
use std::collections::HashSet;

const REFRESH_PERIOD: Duration = Duration::from_secs(5);

async fn start_v1(supported: bool) -> (Harness, Controls, String) {
    let (mut h, c) = start(Daemon::Skills(supported)).await;
    let init = h.initialize(1, json!({"protocolVersion":1})).await;
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");
    let cwd = h._home.path().canonicalize().unwrap();
    (h, c, cwd.to_string_lossy().into_owned())
}

async fn start_v2(supported: bool) -> (Harness, Controls, String) {
    let (mut h, c) = start_with(Daemon::Skills(supported), true, 64 * 1024, String::new()).await;
    let init = h
        .initialize(
            1,
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"}}),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], 2, "{init}");
    let cwd = h._home.path().canonicalize().unwrap();
    (h, c, cwd.to_string_lossy().into_owned())
}

fn empty_page(through: u64) -> Value {
    json!({"events":[],"through":through,"nextAfter":through,"done":true})
}

fn skill_reply(entries: &[(&str, &str)]) -> Value {
    let skills: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(idx, (name, description))| {
            json!({
                "id": format!("skill-{idx}"),
                "name": name,
                "description": description,
                "userInvocable": true
            })
        })
        .collect();
    json!({"skills": skills})
}

fn command_names(update: &Value) -> Vec<String> {
    let commands = update
        .get("availableCommands")
        .or_else(|| update.pointer("/params/update/availableCommands"))
        .or_else(|| update.pointer("/result/availableCommands"))
        .unwrap_or_else(|| panic!("no availableCommands in {update}"));
    commands
        .as_array()
        .unwrap()
        .iter()
        .map(|cmd| cmd["name"].as_str().unwrap().to_owned())
        .collect()
}

fn turn_end(seq: u64, turn_id: &str) -> Value {
    turn(turn_id, seq, Some("end_turn"))
}

async fn settle() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

async fn advance_by(duration: Duration) {
    tokio::time::pause();
    tokio::time::advance(duration).await;
    settle().await;
    tokio::time::resume();
}

async fn advance_cycle() {
    advance_by(REFRESH_PERIOD + Duration::from_millis(1)).await;
}

async fn open_v1_new_with(
    h: &mut Harness,
    c: &mut Controls,
    req_id: u64,
    cwd: &str,
    id: &str,
) -> Value {
    h.request(req_id, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    c.answer("session.create", json!({"sessionId":id,"sequence":1}))
        .await;
    c.answer("session.attach", json!({"sequence":1})).await;
    c.directory("main").await;
    c.answer("session.history", empty_page(1)).await;
    c.answer(
        "session.turn.get",
        json!({"branchId":"main","through":1,"turn":null}),
    )
    .await;
    let initial = h.frame().await;
    assert_eq!(
        initial["params"]["update"]["sessionUpdate"], "available_commands_update",
        "{initial}"
    );
    let reply = h.frame().await;
    assert_eq!(reply["id"], req_id, "{reply}");
    assert_eq!(reply["result"]["sessionId"], id, "{reply}");
    initial
}

async fn open_v1_new(h: &mut Harness, c: &mut Controls, cwd: &str, id: &str) -> Value {
    open_v1_new_with(h, c, 2, cwd, id).await
}

async fn open_v2_new_with(
    h: &mut Harness,
    c: &mut Controls,
    req_id: u64,
    cwd: &str,
    id: &str,
) -> Value {
    h.request(req_id, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    c.answer("session.create", json!({"sessionId":id,"sequence":1}))
        .await;
    c.answer("session.attach", json!({"sequence":1})).await;
    c.directory("main").await;
    c.answer("session.history", empty_page(1)).await;
    c.answer(
        "session.turn.get",
        json!({"branchId":"main","through":1,"turn":null}),
    )
    .await;
    let reply = h.frame().await;
    assert_eq!(reply["id"], req_id, "{reply}");
    assert_eq!(reply["result"]["sessionId"], id, "{reply}");
    reply
}

async fn open_v2_new(h: &mut Harness, c: &mut Controls, cwd: &str, id: &str) -> Value {
    open_v2_new_with(h, c, 2, cwd, id).await
}

async fn assert_no_extra_commands(h: &mut Harness, c: &mut Controls, req_id: u64) {
    settle().await;
    h.request(req_id, "session/list", json!({})).await;
    let list_method = c.call("session.list").await;
    c.ok(&list_method, json!([]));
    let frame = h.frame().await;
    assert_eq!(
        frame["id"], req_id,
        "unexpected update before list reply: {frame}"
    );
}

async fn drain_skills_barrier(h: &mut Harness, c: &mut Controls, req_id: u64) -> Vec<Value> {
    settle().await;
    h.request(req_id, "session/list", json!({})).await;
    let mut skills = Vec::new();
    loop {
        let frame = timeout_at(c.deadline, c.native.recv())
            .await
            .expect("waiting for session.list barrier")
            .unwrap();
        match frame["method"].as_str() {
            Some("session.skills") => skills.push(frame),
            Some("session.list") => {
                c.ok(&frame, json!([]));
                break;
            }
            other => panic!("unexpected native method {other:?}: {frame}"),
        }
    }
    let reply = h.frame().await;
    assert_eq!(
        reply["id"], req_id,
        "unexpected update before list: {reply}"
    );
    skills
}

async fn expect_skills_reads(
    h: &mut Harness,
    c: &mut Controls,
    count: usize,
    barrier_id: u64,
) -> Vec<Value> {
    let mut reads = Vec::with_capacity(count);
    for _ in 0..count {
        reads.push(c.call("session.skills").await);
    }
    let extra = drain_skills_barrier(h, c, barrier_id).await;
    assert!(
        extra.is_empty(),
        "expected exactly {count} session.skills reads, got {} extra: {extra:?}",
        extra.len()
    );
    reads
}

async fn next_native(c: &mut Controls, method: &str) -> Value {
    let frame = timeout_at(c.deadline, c.native.recv())
        .await
        .unwrap_or_else(|_| panic!("waiting for {method}"))
        .unwrap();
    assert_eq!(frame["method"], method, "{frame}");
    frame
}

#[tokio::test]
async fn v1_and_v2_advertise_filtered_skills_on_create_load_resume_fork_and_members() {
    let sample_skills = json!({"skills":[
        {"id":"1","name":"review-check","description":"Review checklist","userInvocable":true},
        {"id":"2","name":"hidden-skill","description":"Model only","userInvocable":false},
        {"id":"3","name":"has space","description":"Invalid space","userInvocable":true},
        {"id":"4","name":"trailing.","description":"Invalid dot","userInvocable":true},
        {"id":"5","name":"","description":"Empty","userInvocable":true},
        {"id":"6","name":"review-check","description":"Duplicate dropped","userInvocable":true},
        {"id":"7","name":"deploy_v2.1","description":"Deploy release","userInvocable":true}
    ]});

    {
        let (mut h, mut c, cwd) = start_v1(true).await;
        let initial = open_v1_new(&mut h, &mut c, &cwd, "session").await;
        assert_eq!(command_names(&initial), ["compact"]);
        let read = c.call("session.skills").await;
        assert_eq!(
            read["params"],
            json!({"sessionId":"session","branchId":"main"})
        );
        c.ok(&read, sample_skills.clone());
        let updated = h.frame().await;
        assert_eq!(
            updated["params"]["update"]["sessionUpdate"], "available_commands_update",
            "{updated}"
        );
        assert_eq!(
            command_names(&updated),
            ["compact", "skill:review-check", "skill:deploy_v2.1"]
        );
        let cmds = updated["params"]["update"]["availableCommands"]
            .as_array()
            .unwrap();
        assert_eq!(cmds[1]["description"], "Review checklist");
        assert!(cmds[1]["input"]["hint"].is_string(), "{}", cmds[1]);
        assert_eq!(cmds[2]["description"], "Deploy release");

        h.request(
            3,
            "session/load",
            json!({"sessionId":"loaded","cwd":cwd,"mcpServers":[]}),
        )
        .await;
        c.answer("session.attach", json!({"sequence":2})).await;
        c.directory("main").await;
        c.answer("session.history", empty_page(2)).await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":2,"turn":null}),
        )
        .await;
        assert_eq!(command_names(&h.frame().await), ["compact"]);
        assert_eq!(h.frame().await["id"], 3);
        let load_read = c.call("session.skills").await;
        assert_eq!(
            load_read["params"],
            json!({"sessionId":"loaded","branchId":"main"})
        );
        c.ok(&load_read, skill_reply(&[("loaded-skill", "Loaded")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:loaded-skill"]
        );

        h.request(
            4,
            "session/resume",
            json!({"sessionId":"resumed","cwd":cwd,"mcpServers":[]}),
        )
        .await;
        c.answer("session.attach", json!({"sequence":3})).await;
        c.directory("main").await;
        c.answer("session.history", empty_page(3)).await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":3,"turn":null}),
        )
        .await;
        assert_eq!(command_names(&h.frame().await), ["compact"]);
        assert_eq!(h.frame().await["id"], 4);
        let resume_read = c.call("session.skills").await;
        assert_eq!(
            resume_read["params"],
            json!({"sessionId":"resumed","branchId":"main"})
        );
        c.ok(&resume_read, skill_reply(&[("resumed-skill", "Resumed")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:resumed-skill"]
        );

        h.request(
            5,
            "session/fork",
            json!({"sessionId":"session","cwd":cwd,"mcpServers":[]}),
        )
        .await;
        c.answer(
            "session.list",
            json!([{"sessionId":"session","cwd":cwd,"branches":{"defaultBranchId":"main"}}]),
        )
        .await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":1,"turn":null}),
        )
        .await;
        c.answer("session.fork", json!({"sessionId":"forked","sequence":1}))
            .await;
        c.answer("session.attach", json!({"sequence":1})).await;
        c.directory("main").await;
        c.answer("session.history", empty_page(1)).await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":1,"turn":null}),
        )
        .await;
        assert_eq!(command_names(&h.frame().await), ["compact"]);
        let fork_reply = h.frame().await;
        assert_eq!(fork_reply["id"], 5, "{fork_reply}");
        assert_eq!(fork_reply["result"]["sessionId"], "forked");
        let fork_read = c.call("session.skills").await;
        assert_eq!(
            fork_read["params"],
            json!({"sessionId":"forked","branchId":"main"})
        );
        c.ok(&fork_read, skill_reply(&[("forked-skill", "Forked")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:forked-skill"]
        );

        h.request(
            6,
            "session/load",
            json!({"sessionId":"member","cwd":cwd,"mcpServers":[]}),
        )
        .await;
        c.answer(
            "session.attach",
            json!({"sequence":1,"origin":"internal","parentSessionId":"session"}),
        )
        .await;
        c.directory("main").await;
        c.answer("session.history", empty_page(1)).await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":1,"turn":null}),
        )
        .await;
        assert_eq!(command_names(&h.frame().await), ["compact"]);
        assert_eq!(h.frame().await["id"], 6);
        let member_read = c.call("session.skills").await;
        assert_eq!(
            member_read["params"],
            json!({"sessionId":"member","branchId":"main"})
        );
        c.ok(&member_read, skill_reply(&[("member-skill", "Member")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:member-skill"]
        );

        h.finish().await;
    }

    {
        let (mut h, mut c, cwd) = start_v2(true).await;
        let created = open_v2_new(&mut h, &mut c, &cwd, "session").await;
        assert_eq!(command_names(&created), ["compact"]);
        let read = c.call("session.skills").await;
        assert_eq!(
            read["params"],
            json!({"sessionId":"session","branchId":"main"})
        );
        c.ok(&read, sample_skills);
        let updated = h.frame().await;
        assert_eq!(
            updated["params"]["update"]["sessionUpdate"], "available_commands_update",
            "{updated}"
        );
        assert_eq!(
            command_names(&updated),
            ["compact", "skill:review-check", "skill:deploy_v2.1"]
        );
        let cmds = updated["params"]["update"]["availableCommands"]
            .as_array()
            .unwrap();
        assert_eq!(cmds[1]["description"], "Review checklist");
        assert_eq!(cmds[1]["input"]["type"], "text");
        assert!(cmds[1]["input"]["hint"].is_string(), "{}", cmds[1]);

        c.event(
            "main",
            json!({
                "id": "req-1",
                "sequence": 2,
                "create_at": 2,
                "type": "collaboration",
                "name": "request",
                "data": {
                    "turn_id": "turn",
                    "request_id": "request",
                    "call_id": "req-1",
                    "target": {"kind": "agent", "agent_id": "helper"},
                    "prompt": "do work",
                    "title": "Helper"
                }
            }),
        );
        c.event(
            "main",
            json!({
                "id": "del-1",
                "sequence": 3,
                "create_at": 3,
                "type": "collaboration",
                "name": "delivered",
                "data": {
                    "op_event_id": "req-1",
                    "status": "ok",
                    "agent_id": "helper",
                    "session_id": "child-member"
                }
            }),
        );
        h.request(3, "session/list", json!({})).await;
        let list_method = c.call("session.list").await;
        c.ok(&list_method, json!([]));
        let mut saw_child = false;
        loop {
            let frame = h.frame().await;
            if frame.get("id") == Some(&json!(3)) {
                break;
            }
            assert_ne!(
                frame["params"]["update"]["sessionUpdate"], "available_commands_update",
                "v2 child announcement must not emit available_commands_update: {frame}"
            );
            if frame["params"]["update"]["sessionUpdate"] == "subagent_update" {
                saw_child = true;
            }
        }
        assert!(saw_child, "expected v2 child subagent_update");

        advance_cycle().await;
        let req = c.call("session.skills").await;
        assert_eq!(
            req["params"],
            json!({"sessionId":"session","branchId":"main"}),
            "v2 child must not be queried for skills: {req}"
        );
        c.ok(&req, skill_reply(&[("review-check", "Review checklist")]));
        let parent_update = h.frame().await;
        assert_eq!(parent_update["params"]["sessionId"], "session");
        assert_eq!(
            command_names(&parent_update),
            ["compact", "skill:review-check"]
        );
        assert_no_extra_commands(&mut h, &mut c, 4).await;

        h.request(
            5,
            "session/resume",
            json!({"sessionId":"resumed","cwd":cwd}),
        )
        .await;
        c.answer("session.attach", json!({"sequence":2})).await;
        c.directory("main").await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":2,"turn":null}),
        )
        .await;
        c.answer("session.history", empty_page(2)).await;
        c.directory("main").await;
        let state = h.frame().await;
        assert_eq!(state["params"]["update"]["state"], "idle", "{state}");
        let resumed = h.frame().await;
        assert_eq!(resumed["id"], 5, "{resumed}");
        assert_eq!(command_names(&resumed), ["compact"]);
        let resume_read = c.call("session.skills").await;
        assert_eq!(
            resume_read["params"],
            json!({"sessionId":"resumed","branchId":"main"})
        );
        c.ok(&resume_read, skill_reply(&[("resumed-skill", "Resumed")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:resumed-skill"]
        );

        h.request(6, "session/fork", json!({"sessionId":"session","cwd":cwd}))
            .await;
        c.answer(
            "session.list",
            json!([{"sessionId":"session","cwd":cwd,"branches":{"defaultBranchId":"main"}}]),
        )
        .await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":1,"turn":null}),
        )
        .await;
        c.answer("session.fork", json!({"sessionId":"forked","sequence":1}))
            .await;
        c.answer("session.attach", json!({"sequence":1})).await;
        c.directory("main").await;
        c.directory("main").await;
        c.directory("main").await;
        let forked = h.frame().await;
        assert_eq!(forked["id"], 6, "{forked}");
        assert_eq!(forked["result"]["sessionId"], "forked", "{forked}");
        assert_eq!(command_names(&forked), ["compact"]);
        c.answer("session.attach", json!({"sequence":1})).await;
        c.directory("main").await;
        c.answer("session.history", empty_page(1)).await;
        let fork_read = c.call("session.skills").await;
        assert_eq!(
            fork_read["params"],
            json!({"sessionId":"forked","branchId":"main"})
        );
        c.ok(&fork_read, skill_reply(&[("forked-skill", "Forked")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:forked-skill"]
        );

        h.finish().await;
    }
}

#[tokio::test]
async fn older_server_without_session_skills_behaves_unchanged() {
    for is_v2 in [false, true] {
        let (mut h, mut c, cwd) = if is_v2 {
            start_v2(false).await
        } else {
            start_v1(false).await
        };
        if is_v2 {
            let created = open_v2_new(&mut h, &mut c, &cwd, "session").await;
            assert_eq!(command_names(&created), ["compact"]);
            c.event("main", turn_end(2, "t1"));
            h.state("running").await;
            h.state("idle").await;
        } else {
            let initial = open_v1_new(&mut h, &mut c, &cwd, "session").await;
            assert_eq!(command_names(&initial), ["compact"]);
            c.event("main", turn_end(2, "t1"));
        }
        for cycle in 0..3u64 {
            advance_cycle().await;
            assert_no_extra_commands(&mut h, &mut c, 10 + cycle).await;
        }
        h.finish().await;
    }
}

#[tokio::test]
async fn periodic_refresh_picks_up_idle_changes_and_skips_unchanged_cycles() {
    for is_v2 in [false, true] {
        let (mut h, mut c, cwd) = if is_v2 {
            start_v2(true).await
        } else {
            start_v1(true).await
        };
        if is_v2 {
            open_v2_new(&mut h, &mut c, &cwd, "session").await;
        } else {
            open_v1_new(&mut h, &mut c, &cwd, "session").await;
        }
        let initial = c.call("session.skills").await;
        c.ok(&initial, skill_reply(&[("alpha", "Alpha skill")]));
        assert_eq!(command_names(&h.frame().await), ["compact", "skill:alpha"]);

        for cycle in 0..3u64 {
            advance_cycle().await;
            let poll = c.call("session.skills").await;
            c.ok(&poll, skill_reply(&[("alpha", "Alpha skill")]));
            assert_no_extra_commands(&mut h, &mut c, 10 + cycle).await;
        }

        advance_cycle().await;
        let added = c.call("session.skills").await;
        c.ok(
            &added,
            skill_reply(&[("alpha", "Alpha skill"), ("user-only", "User invoked only")]),
        );
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:alpha", "skill:user-only"]
        );

        advance_cycle().await;
        let disabled = c.call("session.skills").await;
        c.ok(&disabled, skill_reply(&[("alpha", "Alpha skill")]));
        assert_eq!(command_names(&h.frame().await), ["compact", "skill:alpha"]);

        h.finish().await;
    }
}

#[tokio::test]
async fn slow_and_failed_skills_reads_do_not_block_or_drop_commands() {
    for is_v2 in [false, true] {
        let (mut h, mut c, cwd) = if is_v2 {
            start_v2(true).await
        } else {
            start_v1(true).await
        };
        if is_v2 {
            let created = open_v2_new(&mut h, &mut c, &cwd, "session").await;
            assert_eq!(command_names(&created), ["compact"]);
        } else {
            let initial = open_v1_new(&mut h, &mut c, &cwd, "session").await;
            assert_eq!(command_names(&initial), ["compact"]);
        }

        let slow = c.call("session.skills").await;

        if is_v2 {
            h.unkeyed(3, "hello").await;
            c.queued("in-1", 2).await;
            c.event("main", terminal("in-1", 3, "applied"));
            assert_eq!(h.reply(3).await["result"]["messageId"], "in-1");
        } else {
            h.request(
                3,
                "session/prompt",
                json!({"sessionId":"session","prompt":[{"type":"text","text":"hello"}]}),
            )
            .await;
            let submit = next_native(&mut c, "session.submit").await;
            let submission_id = submit["params"]["submissionId"]
                .as_str()
                .unwrap()
                .to_owned();
            c.ok(
                &submit,
                json!({"event":{"id":"in-1","sequence":2,"create_at":1,"type":"input","name":"message","data":{"submission_id":submission_id,"user":{"content":[{"type":"text","text":"hello"}]}}}}),
            );
            c.event(
                "main",
                json!({"id":"in-1","sequence":2,"create_at":1,"type":"input","name":"message","data":{"submission_id":submission_id,"user":{"content":[{"type":"text","text":"hello"}]}}}),
            );
            c.event(
                "main",
                json!({"id":"ts-1","sequence":3,"create_at":1,"type":"turn","name":"start","data":{"turn_id":"t1"}}),
            );
            c.event(
                "main",
                json!({"id":"ic-1","sequence":4,"create_at":1,"type":"input","name":"consumed","data":{"input_id":"in-1"}}),
            );
            c.event("main", turn_end(5, "t1"));
            let prompt_reply = h.frame().await;
            assert_eq!(prompt_reply["id"], 3, "{prompt_reply}");
            assert_eq!(prompt_reply["result"]["stopReason"], "end_turn");
        }

        c.reject(&slow, "skills_unavailable");
        assert_no_extra_commands(&mut h, &mut c, 4).await;

        advance_cycle().await;
        let loaded = c.call("session.skills").await;
        c.ok(&loaded, skill_reply(&[("alpha", "Alpha skill")]));
        assert_eq!(command_names(&h.frame().await), ["compact", "skill:alpha"]);

        advance_cycle().await;
        let failing = c.call("session.skills").await;
        c.reject(&failing, "skills_unavailable");
        assert_no_extra_commands(&mut h, &mut c, 5).await;

        advance_cycle().await;
        let unchanged = c.call("session.skills").await;
        c.ok(&unchanged, skill_reply(&[("alpha", "Alpha skill")]));
        assert_no_extra_commands(&mut h, &mut c, 6).await;

        h.finish().await;
    }
}

#[tokio::test]
async fn v1_reload_rollback_and_rejected_delete_preserve_and_refresh_skills() {
    let (mut h, mut c, cwd) = start_v1(true).await;
    open_v1_new(&mut h, &mut c, &cwd, "session").await;
    let first = c.call("session.skills").await;
    c.ok(&first, skill_reply(&[("alpha", "Alpha skill")]));
    assert_eq!(command_names(&h.frame().await), ["compact", "skill:alpha"]);

    h.request(
        3,
        "session/load",
        json!({"sessionId":"session","cwd":cwd,"mcpServers":[]}),
    )
    .await;
    c.answer("session.attach", json!({"sequence":1})).await;
    c.directory("main").await;
    c.answer("session.history", empty_page(1)).await;
    c.answer(
        "session.turn.get",
        json!({"branchId":"main","through":1,"turn":null}),
    )
    .await;
    let reload_cmds = h.frame().await;
    assert_eq!(
        command_names(&reload_cmds),
        ["compact", "skill:alpha"],
        "same-branch reload must not drop skills before re-read"
    );
    assert_eq!(h.frame().await["id"], 3);
    let reload_read = c.call("session.skills").await;
    c.reject(&reload_read, "skills_unavailable");
    assert_no_extra_commands(&mut h, &mut c, 4).await;

    advance_cycle().await;
    let inflight = match drain_skills_barrier(&mut h, &mut c, 40).await.pop() {
        Some(call) => call,
        None => {
            advance_cycle().await;
            c.call("session.skills").await
        }
    };
    h.request(
        5,
        "session/load",
        json!({"sessionId":"session","cwd":cwd,"mcpServers":[]}),
    )
    .await;
    let failed_attach = c.call("session.attach").await;
    c.reject(&failed_attach, "session_unavailable");
    let load_err = h.frame().await;
    assert_eq!(load_err["id"], 5, "{load_err}");
    assert!(load_err.get("error").is_some(), "{load_err}");
    assert_no_extra_commands(&mut h, &mut c, 6).await;

    c.ok(
        &inflight,
        skill_reply(&[("alpha", "Alpha skill"), ("beta", "Beta skill")]),
    );
    assert_eq!(
        command_names(&h.frame().await),
        ["compact", "skill:alpha", "skill:beta"]
    );

    advance_cycle().await;
    let during_delete = c.call("session.skills").await;
    h.request(7, "session/delete", json!({"sessionId":"session"}))
        .await;
    let delete_call = c.call("session.delete").await;
    c.ok(&during_delete, skill_reply(&[("dropped", "During delete")]));
    c.reject(&delete_call, "delete_refused");
    let delete_err = h.frame().await;
    assert_eq!(delete_err["id"], 7, "{delete_err}");
    assert!(delete_err.get("error").is_some(), "{delete_err}");
    assert_no_extra_commands(&mut h, &mut c, 8).await;

    advance_cycle().await;
    let after_delete = c.call("session.skills").await;
    c.ok(&after_delete, skill_reply(&[("gamma", "Gamma skill")]));
    assert_eq!(command_names(&h.frame().await), ["compact", "skill:gamma"]);

    h.finish().await;
}

#[tokio::test]
async fn branch_switch_and_reconnect_drop_stale_and_downgrade_cleanly() {
    {
        let (mut h, mut c, cwd) = start_v2(true).await;
        open_v2_new(&mut h, &mut c, &cwd, "session").await;
        let stale_main = c.call("session.skills").await;

        c.event("main", resume::changed("child", 2));
        c.answer(
            "session.turn.get",
            json!({"branchId":"child","through":3,"turn":null}),
        )
        .await;
        c.answer("session.history", empty_page(3)).await;
        c.directory("child").await;
        let warning = h.frame().await;
        assert_eq!(
            warning["params"]["update"]["sessionUpdate"], "notice",
            "{warning}"
        );

        c.ok(&stale_main, skill_reply(&[("main-only", "Stale")]));
        let child_read = c.call("session.skills").await;
        assert_eq!(
            child_read["params"],
            json!({"sessionId":"session","branchId":"child"})
        );
        c.ok(&child_read, skill_reply(&[("child-skill", "Child")]));
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:child-skill"]
        );

        advance_cycle().await;
        let before_drop = match drain_skills_barrier(&mut h, &mut c, 40).await.pop() {
            Some(call) => call,
            None => {
                advance_cycle().await;
                c.call("session.skills").await
            }
        };
        assert_eq!(
            before_drop["params"],
            json!({"sessionId":"session","branchId":"child"})
        );
        c.frames.send(json!("reconnected-v2")).unwrap();
        assert_eq!(c.next_method().await, "reconnected");
        c.answer("session.attach", json!({"sequence":4})).await;
        c.answer(
            "session.branches",
            json!({"defaultBranchId":"child","branches":[{"branchId":"child","head":4,"state":"open"}]}),
        )
        .await;
        c.answer("session.history", empty_page(4)).await;
        let info = h.frame().await;
        assert_eq!(
            info["params"]["update"]["sessionUpdate"], "session_info_update",
            "{info}"
        );
        let after_reconnect = c.call("session.skills").await;
        assert_eq!(
            after_reconnect["params"],
            json!({"sessionId":"session","branchId":"child"}),
            "reconnect must clear in-flight reads so the session can refresh again"
        );
        c.ok(
            &after_reconnect,
            skill_reply(&[("reconnected-skill", "Fresh")]),
        );
        assert_eq!(
            command_names(&h.frame().await),
            ["compact", "skill:reconnected-skill"]
        );
        drop(before_drop);

        c.frames.send(json!("legacy")).unwrap();
        assert_eq!(c.next_method().await, "reconnected");
        c.answer("session.attach", json!({"sequence":4})).await;
        c.answer(
            "session.branches",
            json!({"defaultBranchId":"child","branches":[{"branchId":"child","head":4,"state":"open"}]}),
        )
        .await;
        c.answer("session.history", empty_page(4)).await;
        let downgraded = loop {
            let frame = h.frame().await;
            if frame["params"]["update"]["sessionUpdate"] == "available_commands_update" {
                break frame;
            }
        };
        assert_eq!(command_names(&downgraded), ["compact"]);

        h.request(
            3,
            "session/resume",
            json!({"sessionId":"session","cwd":cwd}),
        )
        .await;
        c.answer("session.attach", json!({"sequence":4})).await;
        c.directory("child").await;
        let resumed = loop {
            let frame = h.frame().await;
            if frame.get("id") == Some(&json!(3)) {
                break frame;
            }
            assert_ne!(
                frame["params"]["update"]["sessionUpdate"], "available_commands_update",
                "legacy resume must not emit extra available_commands_update: {frame}"
            );
        };
        assert_eq!(command_names(&resumed), ["compact"]);
        advance_cycle().await;
        assert_no_extra_commands(&mut h, &mut c, 4).await;

        h.finish().await;
    }

    {
        let (mut h, mut c, cwd) = start_v1(true).await;
        open_v1_new(&mut h, &mut c, &cwd, "session").await;
        let first = c.call("session.skills").await;
        c.ok(&first, skill_reply(&[("alpha", "Alpha")]));
        assert_eq!(command_names(&h.frame().await), ["compact", "skill:alpha"]);

        c.frames.send(json!("legacy")).unwrap();
        assert_eq!(c.next_method().await, "reconnected");
        c.answer("session.attach", json!({"sequence":1})).await;
        c.directory("main").await;
        c.answer("session.history", empty_page(1)).await;
        c.answer(
            "session.turn.get",
            json!({"branchId":"main","through":1,"turn":null}),
        )
        .await;
        let info = h.frame().await;
        assert_eq!(
            info["params"]["update"]["sessionUpdate"], "session_info_update",
            "{info}"
        );
        let recovered_cmds = h.frame().await;
        assert_eq!(
            recovered_cmds["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        assert_eq!(command_names(&recovered_cmds), ["compact"]);
        let config_update = h.frame().await;
        assert_eq!(
            config_update["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );
        advance_cycle().await;
        assert_no_extra_commands(&mut h, &mut c, 5).await;

        h.finish().await;
    }
}

#[tokio::test]
async fn stalled_read_isolates_session_and_inflight_cap_is_sixteen() {
    {
        let (mut h, mut c, cwd) = start_v2(true).await;
        open_v2_new_with(&mut h, &mut c, 2, &cwd, "healthy").await;
        let healthy_initial = c.call("session.skills").await;
        assert_eq!(healthy_initial["params"]["sessionId"], "healthy");
        c.ok(&healthy_initial, skill_reply(&[("one", "First")]));
        let update1 = h.frame().await;
        assert_eq!(update1["params"]["sessionId"], "healthy");
        assert_eq!(command_names(&update1), ["compact", "skill:one"]);

        open_v2_new_with(&mut h, &mut c, 3, &cwd, "stalled").await;
        let stalled_req = c.call("session.skills").await;
        assert_eq!(stalled_req["params"]["sessionId"], "stalled");

        for (step, name) in [(10u64, "two"), (11u64, "three")] {
            advance_cycle().await;
            let poll = c.call("session.skills").await;
            assert_eq!(
                poll["params"]["sessionId"], "healthy",
                "stalled session must not receive a second in-flight read: {poll}"
            );
            c.ok(&poll, skill_reply(&[(name, "Updated")]));
            let upd = h.frame().await;
            assert_eq!(upd["params"]["sessionId"], "healthy");
            assert_eq!(command_names(&upd), ["compact", &format!("skill:{name}")]);
            assert_no_extra_commands(&mut h, &mut c, step).await;
        }

        c.ok(&stalled_req, skill_reply(&[("late", "Late reply")]));
        let late_upd = h.frame().await;
        assert_eq!(late_upd["params"]["sessionId"], "stalled");
        assert_eq!(command_names(&late_upd), ["compact", "skill:late"]);

        h.finish().await;
    }

    {
        let (mut h, mut c, cwd) = start_v1(true).await;
        let all: Vec<String> = (1..=20).map(|i| format!("s{i:02}")).collect();
        for (idx, id) in all.iter().enumerate() {
            open_v1_new_with(&mut h, &mut c, 10 + idx as u64, &cwd, id).await;
            let init_read = c.call("session.skills").await;
            assert_eq!(init_read["params"]["sessionId"], id.as_str());
            c.ok(&init_read, skill_reply(&[("init", "Init")]));
            let upd = h.frame().await;
            assert_eq!(upd["params"]["sessionId"], id.as_str());
            assert_eq!(command_names(&upd), ["compact", "skill:init"]);
        }

        advance_cycle().await;
        let warmup = drain_skills_barrier(&mut h, &mut c, 99).await;
        assert!(
            warmup.len() <= 16,
            "warmup in-flight reads exceeded connection cap: {}",
            warmup.len()
        );
        for req in &warmup {
            c.ok(req, skill_reply(&[("warm", "Warmup")]));
        }
        for _ in 0..warmup.len() {
            let upd = h.frame().await;
            assert_eq!(command_names(&upd), ["compact", "skill:warm"]);
        }

        advance_cycle().await;
        let first_batch = expect_skills_reads(&mut h, &mut c, 16, 100).await;
        let first_ids: HashSet<String> = first_batch
            .iter()
            .map(|req| req["params"]["sessionId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(first_ids.len(), 16, "duplicate session in first tick");
        for req in &first_batch {
            c.ok(req, skill_reply(&[("b1", "Batch 1")]));
        }
        for _ in 0..first_batch.len() {
            let upd = h.frame().await;
            assert_eq!(command_names(&upd), ["compact", "skill:b1"]);
        }

        let remaining: HashSet<String> = all
            .iter()
            .filter(|id| !first_ids.contains(id.as_str()))
            .cloned()
            .collect();
        assert_eq!(remaining.len(), 4);

        advance_cycle().await;
        let second_batch = expect_skills_reads(&mut h, &mut c, 16, 101).await;
        let second_ids: HashSet<String> = second_batch
            .iter()
            .map(|req| req["params"]["sessionId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(second_ids.len(), 16, "duplicate session in second tick");
        for id in &remaining {
            assert!(
                second_ids.contains(id),
                "session {id} missed next tick after in-flight reads cleared: {second_ids:?}"
            );
        }
        for req in &second_batch {
            c.ok(req, skill_reply(&[("b2", "Batch 2")]));
        }
        for _ in 0..second_batch.len() {
            let upd = h.frame().await;
            assert_eq!(command_names(&upd), ["compact", "skill:b2"]);
        }

        h.finish().await;
    }
}

#[tokio::test]
async fn inflight_cap_holds_at_sixteen_across_cycles_and_refills_oldest() {
    let (mut h, mut c, cwd) = start_v2(true).await;
    let all: Vec<String> = (1..=20).map(|i| format!("s{i:02}")).collect();
    let mut read_seq = std::collections::HashMap::<String, u64>::new();
    let mut seq = 0u64;

    for (idx, id) in all.iter().enumerate() {
        open_v2_new_with(&mut h, &mut c, 10 + idx as u64, &cwd, id).await;
        let init_read = c.call("session.skills").await;
        assert_eq!(init_read["params"]["sessionId"], id.as_str());
        c.ok(&init_read, skill_reply(&[("init", "Init")]));
        let upd = h.frame().await;
        assert_eq!(upd["params"]["sessionId"], id.as_str());
        assert_eq!(command_names(&upd), ["compact", "skill:init"]);
        seq += 1;
        read_seq.insert(id.clone(), seq);
        advance_by(Duration::from_millis(10)).await;
    }

    advance_cycle().await;
    let warmup = drain_skills_barrier(&mut h, &mut c, 99).await;
    assert!(
        warmup.len() <= 16,
        "warmup in-flight reads exceeded cap: {}",
        warmup.len()
    );
    for req in &warmup {
        let id = req["params"]["sessionId"].as_str().unwrap().to_owned();
        c.ok(req, skill_reply(&[("warm", "Warmup")]));
        seq += 1;
        read_seq.insert(id, seq);
    }
    for _ in 0..warmup.len() {
        let upd = h.frame().await;
        assert_eq!(command_names(&upd), ["compact", "skill:warm"]);
    }

    advance_cycle().await;
    let mut held = expect_skills_reads(&mut h, &mut c, 16, 100).await;
    let mut inflight_ids: HashSet<String> = HashSet::new();
    for req in &held {
        let id = req["params"]["sessionId"].as_str().unwrap().to_owned();
        assert!(inflight_ids.insert(id.clone()), "duplicate in-flight {id}");
        seq += 1;
        read_seq.insert(id, seq);
    }

    for cycle in 2..=4u64 {
        advance_cycle().await;
        let extra = drain_skills_barrier(&mut h, &mut c, 100 + cycle).await;
        assert!(
            extra.is_empty(),
            "cycle {cycle} must not exceed 16 connection-wide in-flight reads: {extra:?}"
        );
    }

    let expected_oldest = all
        .iter()
        .filter(|id| !inflight_ids.contains(id.as_str()))
        .min_by_key(|id| (read_seq[*id], (*id).clone()))
        .unwrap()
        .clone();

    h.request(
        200,
        "session/prompt",
        json!({"sessionId": expected_oldest, "prompt":[{"type":"text","text":"ping"}]}),
    )
    .await;
    let submit = next_native(&mut c, "session.submit").await;
    assert_eq!(submit["params"]["sessionId"], expected_oldest, "{submit}");
    let submitted = input(&submit, "in-1", 2);
    c.ok(&submit, inserted(&submit, submitted.clone()));
    c.frames
        .send(json!({
            "jsonrpc":"2.0",
            "method":"session.event",
            "params":{"sessionId":expected_oldest,"branchId":"main","event":submitted}
        }))
        .unwrap();
    c.frames
        .send(json!({
            "jsonrpc":"2.0",
            "method":"session.event",
            "params":{"sessionId":expected_oldest,"branchId":"main","event":terminal("in-1", 3, "applied")}
        }))
        .unwrap();
    let prompt_reply = loop {
        let frame = h.frame().await;
        if frame.get("id") == Some(&json!(200)) {
            break frame;
        }
    };
    assert_eq!(
        prompt_reply["result"]["messageId"], "in-1",
        "{prompt_reply}"
    );

    let released = held.remove(0);
    let released_id = released["params"]["sessionId"].as_str().unwrap().to_owned();
    c.ok(&released, skill_reply(&[("released", "Released")]));
    let released_upd = h.frame().await;
    assert_eq!(released_upd["params"]["sessionId"], released_id);
    assert_eq!(command_names(&released_upd), ["compact", "skill:released"]);

    advance_cycle().await;
    let refilled = expect_skills_reads(&mut h, &mut c, 1, 201).await;
    assert_eq!(
        refilled[0]["params"]["sessionId"], expected_oldest,
        "refilled read must pick the oldest unread session"
    );
    held.extend(refilled);

    open_v2_new_with(&mut h, &mut c, 202, &cwd, "s21").await;
    let immediate_when_full = drain_skills_barrier(&mut h, &mut c, 203).await;
    assert!(
        immediate_when_full.is_empty(),
        "immediate read must not exceed 16 in-flight reads: {immediate_when_full:?}"
    );

    let released2 = held.remove(0);
    let released2_id = released2["params"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    c.ok(&released2, skill_reply(&[("released2", "Released 2")]));
    let released2_upd = h.frame().await;
    assert_eq!(released2_upd["params"]["sessionId"], released2_id);
    assert_eq!(
        command_names(&released2_upd),
        ["compact", "skill:released2"]
    );
    advance_cycle().await;
    let refilled2 = expect_skills_reads(&mut h, &mut c, 1, 204).await;
    assert_eq!(
        refilled2[0]["params"]["sessionId"], "s21",
        "never-read session must take priority when a slot opens"
    );
    held.extend(refilled2);

    for req in &held {
        c.ok(req, skill_reply(&[("init", "Init")]));
    }
    settle().await;
    h.finish().await;
}

#[tokio::test]
async fn close_prune_and_resume_keeps_inflight_read_and_applies_late_reply() {
    let (mut h, mut c, cwd) = start_v2(true).await;
    let created = open_v2_new(&mut h, &mut c, &cwd, "session").await;
    assert_eq!(command_names(&created), ["compact"]);
    let first_read = c.call("session.skills").await;
    assert_eq!(
        first_read["params"],
        json!({"sessionId":"session","branchId":"main"})
    );

    h.request(3, "session/close", json!({"sessionId":"session"}))
        .await;
    c.directory("main").await;
    c.answer(
        "session.list",
        json!([{"sessionId":"session","attachedClients":1}]),
    )
    .await;
    c.answer(
        "session.list",
        json!([{"sessionId":"session","attachedClients":1}]),
    )
    .await;
    c.answer("session.stop", json!({})).await;
    c.answer("session.idle", json!({})).await;
    c.answer("session.idle", json!({})).await;
    assert_eq!(c.next_method().await, "session.detach");
    let closed = h.frame().await;
    assert_eq!(closed["id"], 3, "{closed}");
    assert!(closed.get("result").is_some(), "{closed}");

    advance_cycle().await;
    let during_prune = drain_skills_barrier(&mut h, &mut c, 4).await;
    assert!(
        during_prune.is_empty(),
        "closed session must not start new reads: {during_prune:?}"
    );
    advance_cycle().await;
    let after_prune = drain_skills_barrier(&mut h, &mut c, 5).await;
    assert!(
        after_prune.is_empty(),
        "pruned session must not start new reads: {after_prune:?}"
    );

    h.request(
        6,
        "session/resume",
        json!({"sessionId":"session","cwd":cwd}),
    )
    .await;
    c.answer("session.attach", json!({"sequence":1})).await;
    c.directory("main").await;
    c.answer(
        "session.turn.get",
        json!({"branchId":"main","through":1,"turn":null}),
    )
    .await;
    c.answer("session.history", empty_page(1)).await;
    c.directory("main").await;
    let state = h.frame().await;
    assert_eq!(state["params"]["update"]["state"], "idle", "{state}");
    let resumed = h.frame().await;
    assert_eq!(resumed["id"], 6, "{resumed}");
    assert_eq!(command_names(&resumed), ["compact"]);

    let duplicate = drain_skills_barrier(&mut h, &mut c, 7).await;
    assert!(
        duplicate.is_empty(),
        "reopening while first read is still in flight must not send a second read: {duplicate:?}"
    );

    c.ok(
        &first_read,
        skill_reply(&[("late-from-first", "Old in-flight reply")]),
    );
    let updated = h.frame().await;
    assert_eq!(
        updated["params"]["update"]["sessionUpdate"], "available_commands_update",
        "{updated}"
    );
    assert_eq!(
        command_names(&updated),
        ["compact", "skill:late-from-first"]
    );

    advance_cycle().await;
    let next_read = match drain_skills_barrier(&mut h, &mut c, 8).await.pop() {
        Some(call) => call,
        None => {
            advance_cycle().await;
            c.call("session.skills").await
        }
    };
    c.ok(&next_read, skill_reply(&[("fresh", "Next cycle")]));
    let next_upd = h.frame().await;
    assert_eq!(command_names(&next_upd), ["compact", "skill:fresh"]);

    h.finish().await;
}

#[tokio::test]
async fn v2_does_not_emit_skills_during_resume_or_branch_switch_and_catches_up_after() {
    let (mut h, mut c, cwd) = start_v2(true).await;
    open_v2_new(&mut h, &mut c, &cwd, "session").await;
    let first_read = c.call("session.skills").await;

    h.request(
        3,
        "session/resume",
        json!({"sessionId":"session","cwd":cwd}),
    )
    .await;
    let attach = c.call("session.attach").await;
    c.ok(
        &first_read,
        skill_reply(&[("saved-during-resume", "Saved")]),
    );
    c.reject(&attach, "session_unavailable");
    let resume_err = h.frame().await;
    assert_eq!(resume_err["id"], 3, "{resume_err}");
    assert!(resume_err.get("error").is_some(), "{resume_err}");
    assert_no_extra_commands(&mut h, &mut c, 4).await;

    advance_cycle().await;
    let catchup = c.call("session.skills").await;
    c.ok(&catchup, skill_reply(&[("saved-during-resume", "Saved")]));
    let flushed = h.frame().await;
    assert_eq!(
        flushed["params"]["update"]["sessionUpdate"], "available_commands_update",
        "{flushed}"
    );
    assert_eq!(
        command_names(&flushed),
        ["compact", "skill:saved-during-resume"]
    );

    advance_cycle().await;
    let during_resume = c.call("session.skills").await;
    h.request(
        5,
        "session/resume",
        json!({"sessionId":"session","cwd":cwd}),
    )
    .await;
    let attach2 = c.call("session.attach").await;
    c.ok(&during_resume, skill_reply(&[("during-resume-ok", "Kept")]));
    c.ok(&attach2, json!({"sequence":2}));
    c.directory("main").await;
    let resume_ok = loop {
        let frame = h.frame().await;
        if frame.get("id") == Some(&json!(5)) {
            break frame;
        }
        assert_ne!(
            frame["params"]["update"]["sessionUpdate"], "available_commands_update",
            "must not emit available_commands_update during resume: {frame}"
        );
    };
    assert_eq!(
        command_names(&resume_ok),
        ["compact", "skill:during-resume-ok"]
    );
    let post_resume_read = c.call("session.skills").await;
    c.ok(
        &post_resume_read,
        skill_reply(&[("during-resume-ok", "Kept")]),
    );
    assert_no_extra_commands(&mut h, &mut c, 6).await;

    advance_cycle().await;
    let bounce_read = match drain_skills_barrier(&mut h, &mut c, 41).await.pop() {
        Some(call) => call,
        None => {
            advance_cycle().await;
            c.call("session.skills").await
        }
    };
    c.event("main", resume::changed("child", 4));
    let turn_child = c.call("session.turn.get").await;
    assert_eq!(turn_child["params"]["branchId"], "child");
    c.event("main", resume::changed("main", 5));
    let turn_main = c.call("session.turn.get").await;
    assert_eq!(turn_main["params"]["branchId"], "main");
    c.ok(&bounce_read, skill_reply(&[("during-bounce", "Bounce")]));
    c.reject(&turn_child, "superseded");
    c.ok(
        &turn_main,
        json!({"branchId":"main","through":5,"turn":null}),
    );
    c.answer("session.history", empty_page(5)).await;
    c.directory("main").await;
    let notice = h.frame().await;
    assert_eq!(
        notice["params"]["update"]["sessionUpdate"], "notice",
        "{notice}"
    );
    let after_bounce = h.frame().await;
    assert_eq!(
        after_bounce["params"]["update"]["sessionUpdate"], "available_commands_update",
        "{after_bounce}"
    );
    assert_eq!(
        command_names(&after_bounce),
        ["compact", "skill:during-bounce"]
    );
    let post_switch_read = c.call("session.skills").await;
    c.ok(
        &post_switch_read,
        skill_reply(&[("during-bounce", "Bounce")]),
    );
    assert_no_extra_commands(&mut h, &mut c, 7).await;

    h.finish().await;
}
