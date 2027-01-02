use super::projection::*;
use super::*;

#[test]
fn an_approval_notice_with_mcp_identity_decodes() {
    let notice: ApprovalNotice = serde_json::from_value(json!({
        "sessionId": "s",
        "branchId": "main",
        "requestId": "r",
        "call": {
            "name": "mcp_docs_lookup",
            "input": {"q": "x"},
            "mcp": {"serverId": "docs", "toolName": "lookup/item"}
        },
        "reason": "needs approval"
    }))
    .expect("an approval with call.mcp decodes");
    assert_eq!(notice.call.name, "mcp_docs_lookup");
    assert_eq!(notice.call.input["q"], "x");
    let call = serde_json::to_value(&notice.call).expect("the decoded call serializes");
    assert_eq!(call["mcp"]["serverId"], "docs");
    assert_eq!(call["mcp"]["toolName"], "lookup/item");
}

#[test]
fn an_approval_notice_without_mcp_identity_still_decodes() {
    let notice: ApprovalNotice = serde_json::from_value(json!({
        "sessionId": "s",
        "branchId": "main",
        "requestId": "r",
        "call": {"name": "exec", "input": {"command": "printf hi"}},
        "reason": "needs approval"
    }))
    .expect("an approval without call.mcp decodes");
    assert_eq!(notice.call.name, "exec");
    assert_eq!(notice.call.input["command"], "printf hi");
    let call = serde_json::to_value(&notice.call).expect("the decoded call serializes");
    assert!(call.get("mcp").is_none(), "no mcp was invented: {call}");
    assert!(notice.grant.is_none());
}

#[test]
fn an_approval_notice_decodes_optional_grant() {
    let notice: ApprovalNotice = serde_json::from_value(json!({
        "sessionId": "s",
        "branchId": "main",
        "requestId": "r",
        "call": {"name": "write", "input": {"path": "./data"}},
        "reason": "Hook asks for confirmation",
        "env": "local",
        "grant": {"path": "/outside/secret.txt", "kind": "file", "mode": "write"}
    }))
    .expect("an approval with grant decodes");
    assert_eq!(
        notice.grant,
        Some(dim_agent_types::grant::SessionGrant {
            path: std::path::PathBuf::from("/outside/secret.txt"),
            kind: dim_agent_types::grant::GrantKind::File,
            mode: dim_agent_types::grant::GrantMode::Write,
        })
    );
}

#[test]
fn a_malformed_suggestion_setting_is_an_error_not_a_default() {
    for value in [
        json!({"revision": "r1", "document": {"enabled": true}}),
        json!({"revision": "r1", "document": {"maxChars": 80}}),
        json!({"revision": "r1", "document": {"enabled": true, "maxChars": 80, "extra": 1}}),
        json!({"revision": "r1", "document": "not an object"}),
        json!({"revision": "r1"}),
        json!({"document": {"enabled": true, "maxChars": 80}}),
    ] {
        assert!(
            suggestion_setting(value.clone()).is_err(),
            "{value} was accepted"
        );
    }
    let setting =
        suggestion_setting(json!({"revision":"r1","document":{"enabled":true,"maxChars":120}}))
            .unwrap();
    assert_eq!(setting.revision, "r1");
    assert!(setting.document.enabled);
    assert_eq!(setting.document.max_chars, 120);
    assert_eq!(setting.document.max_unused, 20);
    let with_limit = suggestion_setting(
        json!({"revision":"r2","document":{"enabled":true,"maxChars":120,"maxUnused":30}}),
    )
    .unwrap();
    assert_eq!(with_limit.document.max_unused, 30);
}

#[test]
fn a_malformed_compaction_setting_is_an_error_not_a_default() {
    for value in [
        json!({"revision": "r1", "document": {"default": "a malformed window"}}),
        json!({"revision": "r1", "document": "not an object"}),
        json!({"revision": "r1"}),
        json!({"document": {"default": "15%"}}),
        json!({"revision": "r1", "document": {"default": "15%", "extra": 1}}),
    ] {
        assert!(
            compaction_setting(value.clone()).is_err(),
            "{value} was accepted"
        );
    }
    let setting = compaction_setting(
        json!({"revision":"r1","document":{"default":"auto","models":{"prov/mod":"40%"}}}),
    )
    .unwrap();
    assert_eq!(setting.revision, "r1");
    assert_eq!(
        setting.document.models["prov/mod"],
        dim_agent_types::compaction_settings::CompactionWindowSpec::Percent(40.0)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_compaction_save_writes_the_document_and_reports_a_floor_raise() {
    use dim_agent_types::compaction_settings::{CompactionSettings, CompactionWindowSpec};

    let (mut worker, receiver, sent) = test_worker_compaction(Some(512_000.), None).await;
    worker.session_id = "s1".into();
    let mut document = CompactionSettings::default();
    document
        .models
        .insert("prov/mod".into(), CompactionWindowSpec::Percent(4.0));
    worker
        .command(Command::SaveCompactionSetting {
            expected_revision: "r1".into(),
            document,
            provider_id: "prov".into(),
            model_id: "mod".into(),
            entry: Some(CompactionWindowSpec::Percent(4.0)),
        })
        .await
        .expect("the save is handled");
    let writes: Vec<_> = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request["method"] == "settings.update")
        .cloned()
        .collect();
    assert_eq!(writes.len(), 1, "one write: {writes:?}");
    assert_eq!(writes[0]["params"]["source"], "compaction");
    assert_eq!(writes[0]["params"]["scope"], "user");
    assert_eq!(writes[0]["params"]["document"]["models"]["prov/mod"], "4%");
    let update = receiver
        .try_iter()
        .find(|update| matches!(update, Update::CompactionWrite { .. }))
        .expect("the save answers");
    let Update::CompactionWrite { result, raised } = update else {
        unreachable!()
    };
    let Ok(setting) = result else {
        panic!("the fixture accepts the write: {:?}", result.unwrap_err())
    };
    assert_eq!(
        setting.document.models["prov/mod"],
        CompactionWindowSpec::Percent(4.0)
    );
    assert_eq!(raised, Some((20_480, 32_000)));
}

#[cfg(unix)]
#[tokio::test]
async fn a_compaction_save_above_the_capacity_reports_no_raise() {
    use dim_agent_types::compaction_settings::{CompactionSettings, CompactionWindowSpec};

    let (mut worker, receiver, _sent) = test_worker_compaction(Some(512_000.), None).await;
    worker.session_id = "s1".into();
    let mut document = CompactionSettings::default();
    document
        .models
        .insert("prov/mod".into(), CompactionWindowSpec::Tokens(900_000));
    worker
        .command(Command::SaveCompactionSetting {
            expected_revision: "r1".into(),
            document,
            provider_id: "prov".into(),
            model_id: "mod".into(),
            entry: Some(CompactionWindowSpec::Tokens(900_000)),
        })
        .await
        .expect("the save is handled");
    let update = receiver
        .try_iter()
        .find(|update| matches!(update, Update::CompactionWrite { .. }))
        .expect("the save answers");
    let Update::CompactionWrite { result, raised } = update else {
        unreachable!()
    };
    assert!(result.is_ok());
    assert_eq!(raised, None, "the soft cap is no raise");
}

#[cfg(unix)]
#[tokio::test]
async fn a_compaction_save_without_a_window_writes_as_is() {
    use dim_agent_types::compaction_settings::{CompactionSettings, CompactionWindowSpec};

    let (mut worker, receiver, _sent) = test_worker_compaction(None, None).await;
    worker.session_id = "s1".into();
    let mut document = CompactionSettings::default();
    document
        .models
        .insert("prov/mod".into(), CompactionWindowSpec::Percent(4.0));
    worker
        .command(Command::SaveCompactionSetting {
            expected_revision: "r1".into(),
            document,
            provider_id: "prov".into(),
            model_id: "mod".into(),
            entry: Some(CompactionWindowSpec::Percent(4.0)),
        })
        .await
        .expect("the save is handled");
    let update = receiver
        .try_iter()
        .find(|update| matches!(update, Update::CompactionWrite { .. }))
        .expect("the save answers");
    let Update::CompactionWrite { result, raised } = update else {
        unreachable!()
    };
    assert!(result.is_ok());
    assert_eq!(raised, None, "no window, no raise report");
}

#[cfg(unix)]
#[tokio::test]
async fn a_compaction_save_shapes_against_the_current_models_snapshot() {
    use dim_agent_types::compaction_settings::{CompactionSettings, CompactionWindowSpec};

    let (mut worker, receiver, _sent) = test_worker_compaction(Some(512_000.), None).await;
    worker.session_id = "s1".into();
    worker.model = Some(crate::wire::Configuration {
        provider_id: "prov".into(),
        catalog_provider_id: None,
        model_id: "mod".into(),
        capability_snapshot: Some(Box::new(
            serde_json::from_value(json!({
                "target": {"providerId": "prov", "modelId": "mod"},
                "capabilities": {"modalities": ["text"], "toolCalling": true,
                    "streaming": true, "structuredOutput": true, "vision": false,
                    "audio": false, "reasoning": false,
                    "contextWindow": 64000, "maxOutputTokens": 8192}
            }))
            .unwrap(),
        )),
        model_preferences: None,
        auto_compact_window: None,
        auto_compact_window_explicit: false,
    });
    worker.line_configurations.insert(
        "main".into(),
        LineConfiguration {
            configuration: crate::wire::Configuration {
                provider_id: "prov".into(),
                catalog_provider_id: None,
                model_id: "mod".into(),
                capability_snapshot: Some(Box::new(
                    serde_json::from_value(json!({
                        "target": {"providerId": "prov", "modelId": "mod"},
                        "capabilities": {"modalities": ["text"], "toolCalling": true,
                            "streaming": true, "structuredOutput": true, "vision": false,
                            "audio": false, "reasoning": false,
                            "contextWindow": 128000, "maxOutputTokens": 8192}
                    }))
                    .unwrap(),
                )),
                model_preferences: None,
                auto_compact_window: None,
                auto_compact_window_explicit: false,
            },
            sequence: 0,
        },
    );
    let mut document = CompactionSettings::default();
    document
        .models
        .insert("prov/mod".into(), CompactionWindowSpec::Percent(4.0));
    worker
        .command(Command::SaveCompactionSetting {
            expected_revision: "r1".into(),
            document,
            provider_id: "prov".into(),
            model_id: "mod".into(),
            entry: Some(CompactionWindowSpec::Percent(4.0)),
        })
        .await
        .expect("the save is handled");
    let update = receiver
        .try_iter()
        .find(|update| matches!(update, Update::CompactionWrite { .. }))
        .expect("the save answers");
    let Update::CompactionWrite { result, raised } = update else {
        unreachable!()
    };
    assert!(result.is_ok());
    assert_eq!(
        raised,
        Some((2_560, 6_400)),
        "4% of the current model's 64k window is 2,560, raised to its 6,400 floor"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_compaction_save_shapes_against_the_catalog_without_a_snapshot() {
    use dim_agent_types::compaction_settings::{CompactionSettings, CompactionWindowSpec};

    let (mut worker, receiver, _sent) =
        test_worker_compaction(Some(512_000.), Some(512_000.)).await;
    worker.session_id = "s1".into();
    let mut document = CompactionSettings::default();
    document
        .models
        .insert("prov/mod".into(), CompactionWindowSpec::Percent(4.0));
    worker
        .command(Command::SaveCompactionSetting {
            expected_revision: "r1".into(),
            document,
            provider_id: "prov".into(),
            model_id: "mod".into(),
            entry: Some(CompactionWindowSpec::Percent(4.0)),
        })
        .await
        .expect("the save is handled");
    let update = receiver
        .try_iter()
        .find(|update| matches!(update, Update::CompactionWrite { .. }))
        .expect("the save answers");
    let Update::CompactionWrite { result, raised } = update else {
        unreachable!()
    };
    assert!(result.is_ok());
    assert_eq!(
        raised,
        Some((20_480, 32_000)),
        "the catalog's declared window shapes the raise"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_compaction_save_prefers_the_snapshot_over_the_catalog() {
    use dim_agent_types::compaction_settings::{CompactionSettings, CompactionWindowSpec};

    let (mut worker, receiver, _sent) =
        test_worker_compaction(Some(512_000.), Some(512_000.)).await;
    worker.session_id = "s1".into();
    worker.model = Some(crate::wire::Configuration {
        provider_id: "prov".into(),
        catalog_provider_id: None,
        model_id: "mod".into(),
        capability_snapshot: Some(Box::new(
            serde_json::from_value(json!({
                "target": {"providerId": "prov", "modelId": "mod"},
                "capabilities": {"modalities": ["text"], "toolCalling": true,
                    "streaming": true, "structuredOutput": true, "vision": false,
                    "audio": false, "reasoning": false,
                    "contextWindow": 64000, "maxOutputTokens": 8192}
            }))
            .unwrap(),
        )),
        model_preferences: None,
        auto_compact_window: None,
        auto_compact_window_explicit: false,
    });
    let mut document = CompactionSettings::default();
    document
        .models
        .insert("prov/mod".into(), CompactionWindowSpec::Percent(4.0));
    worker
        .command(Command::SaveCompactionSetting {
            expected_revision: "r1".into(),
            document,
            provider_id: "prov".into(),
            model_id: "mod".into(),
            entry: Some(CompactionWindowSpec::Percent(4.0)),
        })
        .await
        .expect("the save is handled");
    let update = receiver
        .try_iter()
        .find(|update| matches!(update, Update::CompactionWrite { .. }))
        .expect("the save answers");
    let Update::CompactionWrite { result, raised } = update else {
        unreachable!()
    };
    assert!(result.is_ok());
    assert_eq!(
        raised,
        Some((2_560, 6_400)),
        "the adopted snapshot's 64k shapes the raise, not the catalog's 512k"
    );
}

#[test]
fn a_line_notice_reaches_its_own_transcript() {
    let mut main = Projection::default();
    let mut lines =
        std::collections::BTreeMap::from([("b-7c".to_owned(), LineProjection::new("b-7c"))]);
    transcript_mut(&mut main, &mut lines, "b-7c")
        .expect("the line")
        .set_running(true);
    assert!(lines["b-7c"].projection.snapshot().running);
    assert!(!main.snapshot().running, "main is not the line");
    transcript_mut(&mut main, &mut lines, "main")
        .expect("main")
        .set_running(true);
    assert!(main.snapshot().running);
    assert!(
        transcript_mut(&mut main, &mut lines, "unknown").is_none(),
        "an unknown branch has no transcript"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_switch_publishes_the_placeholder_before_the_sessions_state() {
    use crate::model::view::ViewSnapshot;

    let (mut worker, mut receiver, _sent) = test_worker(&TEST_FEATURES).await;
    worker
        .attach("s2".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    let published = |receiver: &mut mpsc::Receiver<Update>| -> Vec<ViewSnapshot> {
        receiver
            .try_iter()
            .filter_map(|update| match update {
                Update::Snapshot(view) => Some(*view),
                _ => None,
            })
            .collect()
    };
    let snapshots = published(&mut receiver);
    let placeholder = snapshots.last().expect("the switch published a snapshot");
    assert_eq!(placeholder.session_id, "s2");
    assert!(placeholder.rows.is_empty(), "the projection is still empty");
    assert!(
        snapshots
            .iter()
            .all(|view| view.lines.iter().all(|line| line.running.is_none())),
        "the switch has no Session state to report yet"
    );

    worker
        .message(Message::Notice {
            method: "session.state".into(),
            params: json!({"sessionId":"s2","branchId":"main","running":true}),
        })
        .await
        .unwrap();
    worker.publish();
    let reported = published(&mut receiver);
    let reported = reported
        .last()
        .expect("the state report published a snapshot");
    assert!(
        reported.lines.iter().all(|line| line.running.is_some()),
        "the report is the Session's state"
    );
    assert!(reported.running, "the report carries the running turn");
}

#[cfg(unix)]
#[tokio::test]
async fn a_stale_fork_ends_with_a_notice_and_fork_failed() {
    let (mut worker, receiver, _sent) = test_worker(&TEST_FEATURES).await;
    worker
        .attach("s2".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    receiver.try_iter().for_each(drop);
    worker
        .command(Command::Fork {
            session_id: "s1".into(),
            projection_id: 0,
            at: 1,
        })
        .await
        .expect("the stale fork is handled");
    let mut notices = Vec::new();
    let mut failed = false;
    for update in receiver.try_iter() {
        match update {
            Update::Notice(message) => notices.push(message),
            Update::ForkFailed => failed = true,
            _ => {}
        }
    }
    assert!(
        notices
            .iter()
            .any(|message| message == "Session attachment changed; pick the message again"),
        "the stale fork says why: {notices:?}"
    );
    assert!(failed, "the stale fork ends the wait");
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_fork_ends_with_fork_failed() {
    let (mut worker, receiver, _sent) =
        test_worker_answering(&TEST_FEATURES, true, None, None, None, None, false).await;
    worker
        .attach("s2".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    receiver.try_iter().for_each(drop);
    let session_id = worker.session_id.clone();
    let projection_id = worker.projection_id;
    worker
        .command(Command::Fork {
            session_id,
            projection_id,
            at: 1,
        })
        .await
        .expect("the refused fork is handled");
    let mut notices = Vec::new();
    let mut failed = false;
    for update in receiver.try_iter() {
        match update {
            Update::Notice(message) => notices.push(message),
            Update::ForkFailed => failed = true,
            _ => {}
        }
    }
    assert!(failed, "the refused fork ends the wait");
    assert!(!notices.is_empty(), "the refused fork says why");
}

#[cfg(unix)]
#[tokio::test]
async fn every_new_session_command_ends_with_its_own_completion() {
    let mut features = TEST_FEATURES.to_vec();
    features.push("report.prepare");
    let (mut worker, receiver, _sent) =
        test_worker_answering(&features, false, Some("refused"), None, None, None, false).await;
    worker
        .attach("s1".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    receiver.try_iter().for_each(drop);

    worker
        .command(Command::Resume("refused".into()))
        .await
        .expect("the refused resume is handled");
    let mut resumed_home = false;
    for update in receiver.try_iter() {
        match update {
            Update::Switched {
                session_id,
                kind: SwitchKind::Resumed,
                ..
            } => {
                assert!(session_id.is_empty(), "the refusal reports Home");
                resumed_home = true;
            }
            Update::NewSessionDone => panic!("the refused resume ended a /new"),
            _ => {}
        }
    }
    assert!(resumed_home, "the refused resume reports Home");

    worker
        .command(Command::NewSession)
        .await
        .expect("the already-Home /new is handled");
    assert_eq!(
        receiver
            .try_iter()
            .filter(|update| matches!(update, Update::NewSessionDone))
            .count(),
        1,
        "the already-Home /new has no completion"
    );

    worker
        .attach("s1".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    receiver.try_iter().for_each(drop);
    worker
        .command(Command::NewSession)
        .await
        .expect("the /new from a Session is handled");
    let mut switched = 0;
    let mut completions = 0;
    for update in receiver.try_iter() {
        match update {
            Update::Switched {
                session_id,
                kind: SwitchKind::New,
                ..
            } => {
                assert!(session_id.is_empty(), "the /new switch reports Home");
                switched += 1;
            }
            Update::NewSessionDone => completions += 1,
            _ => {}
        }
    }
    assert_eq!(switched, 1, "the /new from a Session reports Home once");
    assert_eq!(completions, 1, "the /new from a Session has one completion");
}

#[cfg(unix)]
#[tokio::test]
async fn a_turn_read_rewrites_the_transcript_not_the_lines_live_report() {
    use crate::model::view::ViewSnapshot;

    let (mut worker, mut receiver, _sent) = test_worker(&TEST_FEATURES).await;
    worker
        .attach("s2".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    let published = |receiver: &mut mpsc::Receiver<Update>| -> ViewSnapshot {
        receiver
            .try_iter()
            .filter_map(|update| match update {
                Update::Snapshot(view) => Some(*view),
                _ => None,
            })
            .last()
            .expect("the worker published a snapshot")
    };
    worker
        .message(Message::Notice {
            method: "session.state".into(),
            params: json!({"sessionId":"s2","branchId":"main","running":true}),
        })
        .await
        .unwrap();
    worker.publish();
    let reported = published(&mut receiver);
    assert_eq!(reported.lines[0].running, Some(true));
    assert!(reported.running, "the report is main's running turn");

    worker
        .apply_inventory(
            DEFAULT_BRANCH_ID,
            1,
            "session.turn.get",
            json!({
                "branchId":"main",
                "through":1,
                "turn":{"turnId":"t-1","sequence":1,"ended":true}
            }),
        )
        .expect("the turn read applies");
    worker.publish();
    let replayed = published(&mut receiver);
    assert!(!replayed.running, "the ended turn rewrites the transcript");
    assert_eq!(
        replayed.lines[0].running,
        Some(true),
        "the line keeps the daemon's live report"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn every_live_line_carries_its_own_state_report() {
    let (mut worker, mut receiver, _sent) = test_worker(&TEST_FEATURES).await;
    worker
        .attach("s2".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    let lines = |receiver: &mut mpsc::Receiver<Update>| {
        receiver
            .try_iter()
            .filter_map(|update| match update {
                Update::Snapshot(view) => Some(*view),
                _ => None,
            })
            .last()
            .expect("the worker published a snapshot")
            .lines
    };
    let create = json!({
        "id": "create", "sequence": 1, "create_at": 1000, "type": "branch", "name": "create",
        "data": {
            "at": {"kind": "sequence", "sequence": 0}, "branch": "b-1", "prompt": "Check the parser",
            "source": {"kind": "host", "operation_id": "op"}
        }
    });
    let create: Event = serde_json::from_value(create).unwrap();
    worker.discover_task_branches(&create);
    worker.apply("main", create);
    worker
        .message(Message::Notice {
            method: "session.state".into(),
            params: json!({"sessionId":"s2","branchId":"main","running":false}),
        })
        .await
        .unwrap();
    worker.publish();
    let shown = lines(&mut receiver);
    assert_eq!(
        shown[0].running,
        Some(false),
        "main reported its idle state"
    );
    assert_eq!(shown[1].state, LineState::Waiting);
    assert_eq!(
        shown[1].running, None,
        "the child line has not reported yet"
    );

    worker
        .message(Message::Notice {
            method: "session.state".into(),
            params: json!({"sessionId":"s2","branchId":"b-1","running":true}),
        })
        .await
        .unwrap();
    worker.publish();
    let shown = lines(&mut receiver);
    assert_eq!(
        shown[1].running,
        Some(true),
        "the child line reported its running state"
    );
    assert_eq!(shown[1].state, LineState::Working);
}

#[cfg(unix)]
#[tokio::test]
async fn an_ended_line_is_listed_without_a_state_report() {
    let (mut worker, receiver, _sent) = test_worker(&TEST_FEATURES).await;
    worker
        .attach("s2".into(), SwitchKind::Resumed, true)
        .await
        .expect("the switch attaches");
    let create = json!({
        "id": "create", "sequence": 1, "create_at": 1000, "type": "branch", "name": "create",
        "data": {
            "at": {"kind": "sequence", "sequence": 0}, "branch": "b-gone", "prompt": "Old line",
            "source": {"kind": "host", "operation_id": "op"}
        }
    });
    let ended = json!({
        "id": "ended", "sequence": 2, "create_at": 2000, "type": "branch", "name": "ended",
        "data": {"branch": "b-gone", "endEvent": 2, "source": {"kind": "host", "operation_id": "op"}}
    });
    let create: Event = serde_json::from_value(create).unwrap();
    worker.discover_task_branches(&create);
    worker.apply("main", create);
    let ended: Event = serde_json::from_value(ended).unwrap();
    worker.discover_task_branches(&ended);
    worker.apply("main", ended);
    worker
        .command(Command::FocusLine("b-gone".into()))
        .await
        .unwrap();
    worker
        .message(Message::Notice {
            method: "session.state".into(),
            params: json!({"sessionId":"s2","branchId":"main","running":false}),
        })
        .await
        .unwrap();
    worker.publish();
    let shown = receiver
        .try_iter()
        .filter_map(|update| match update {
            Update::Snapshot(view) => Some(*view),
            _ => None,
        })
        .last()
        .expect("the worker published a snapshot");
    assert_eq!(shown.focus, "b-gone");
    let gone = shown
        .lines
        .iter()
        .find(|line| line.id == "b-gone")
        .expect("the ended line is listed");
    assert_eq!(gone.state, LineState::EndedByOperation);
    assert_eq!(
        gone.running, None,
        "the ended line never sends a state report"
    );
    assert!(
        shown
            .lines
            .iter()
            .filter(|line| line.id == "main")
            .all(|line| line.running.is_some()),
        "main did report"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn live_unread_replies_follow_focus_and_attachment() {
    use rutis::host::CtxHost;
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let _listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let client = Client::open(
        &dim_client::ConnectionConfig {
            endpoint,
            server: dim_client::Server {
                program: std::env::current_exe().unwrap(),
                embedded: false,
            },
            profile: None,
            client_kind: "cli",
            client_name: "dim-cli-test",
            protocol_version: 4,
        },
        false,
    )
    .await
    .unwrap();
    let options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());
    let snapshot = || {
        receiver
            .try_iter()
            .filter_map(|update| match update {
                Update::Snapshot(view) => Some(view),
                _ => None,
            })
            .last()
            .expect("the worker published a snapshot")
    };
    let create = json!({
        "id": "create", "sequence": 1, "create_at": 1000, "type": "branch", "name": "create",
        "data": {
            "at": {"kind": "sequence", "sequence": 0}, "branch": "b-7c", "prompt": "Check the parser",
            "source": {"kind": "tool", "turn_id": "t1", "request_id": "r1", "call_id": "c1"}
        }
    });
    let text_event = |sequence, delta| {
        json!({
            "id": format!("text-{sequence}"), "sequence": sequence, "create_at": 2000,
            "type": "step", "name": "text", "data": {"turn_id": "t2", "request_id": "r2", "delta": delta}
        })
    };
    let reply = |sequence, delta| Message::Notice {
        method: "session.event".into(),
        params: json!({"sessionId": "s1", "branchId": "b-7c", "event": text_event(sequence, delta)}),
    };

    worker.session_id = "s1".into();
    worker.apply("main", serde_json::from_value(create.clone()).unwrap());
    worker.message(reply(1, " ")).await.unwrap();
    worker.publish();
    assert!(snapshot().unread_lines.is_empty());

    worker
        .message(reply(2, "Parser issue found"))
        .await
        .unwrap();
    worker.publish();
    assert_eq!(snapshot().unread_lines, ["b-7c".into()].into());
    worker
        .command(Command::FocusLine("b-7c".into()))
        .await
        .unwrap();
    assert!(snapshot().unread_lines.is_empty());

    worker
        .command(Command::FocusLine("main".into()))
        .await
        .unwrap();
    worker
        .message(reply(2, "Parser issue found"))
        .await
        .unwrap();
    worker.publish();
    assert!(snapshot().unread_lines.is_empty());
    worker.message(reply(3, "More evidence")).await.unwrap();
    worker.publish();
    assert_eq!(snapshot().unread_lines, ["b-7c".into()].into());

    assert_eq!(worker.invalidate_projection(), "s1");
    worker.session_id = "s1".into();
    worker.apply("main", serde_json::from_value(create).unwrap());
    worker.apply(
        "b-7c",
        serde_json::from_value(text_event(3, "More evidence")).unwrap(),
    );
    worker.publish();
    assert!(snapshot().unread_lines.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn a_submit_replys_warning_becomes_a_warning_report() {
    use rutis::host::CtxHost;
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let _listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let client = Client::open(
        &dim_client::ConnectionConfig {
            endpoint,
            server: dim_client::Server {
                program: std::env::current_exe().unwrap(),
                embedded: false,
            },
            profile: None,
            client_kind: "cli",
            client_name: "dim-cli-test",
            protocol_version: 4,
        },
        false,
    )
    .await
    .unwrap();
    let options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());
    let reply = json!({
        "event": {"id": "in-1", "sequence": 1, "create_at": 1000, "type": "input",
            "name": "message", "data": {}},
        "warnings": [{
            "check": "hooks",
            "message": "Hook user did not finish: exited with exit status: 3",
        }],
    });
    worker.report_value_warnings(&Ok(reply));
    let reported = receiver
        .try_iter()
        .find_map(|update| match update {
            Update::Report { text, warning } => Some((text, warning)),
            _ => None,
        })
        .expect("the warning became a report");
    assert_eq!(
        reported,
        (
            "Hook user did not finish: exited with exit status: 3".to_owned(),
            true
        )
    );
}

#[test]
fn a_runtime_change_asks_the_owner_once() {
    use crate::model::session::RuntimeSource;
    let cases = [
        (
            RuntimeAction::Install("node".into()),
            vec![("runtime.install", json!({"name": "node"}))],
        ),
        (
            RuntimeAction::Configure {
                name: "node".into(),
                source: Some(RuntimeSource::System),
                auto: None,
            },
            vec![(
                "runtime.configure",
                json!({"name": "node", "source": "system"}),
            )],
        ),
        (
            RuntimeAction::Configure {
                name: "python".into(),
                source: None,
                auto: Some(false),
            },
            vec![(
                "runtime.configure",
                json!({"name": "python", "auto": false}),
            )],
        ),
    ];
    for (action, calls) in cases {
        assert_eq!(runtime_calls(&action), calls, "{action:?}");
    }
}

#[test]
fn a_session_is_created_in_the_resolved_workspace() {
    let root = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(root.path()).unwrap();
    let mut options = crate::args::Options::parse(
        ["tui", "--cwd", directory.to_str().unwrap()]
            .into_iter()
            .map(str::to_owned),
    )
    .unwrap();
    options.resolve_workspace().unwrap();
    assert_eq!(
        session_create_params(&options)["cwd"],
        directory.to_str().unwrap()
    );
}

#[test]
fn the_catalog_asks_for_the_launch_workspace_the_git_set_or_everything() {
    assert_eq!(
        scope_cwd("/repo/app", &SessionsScope::Local(None)),
        Some(json!("/repo/app"))
    );
    let set = vec!["/repo/app".to_owned(), "/repo-fix/app".to_owned()];
    assert_eq!(
        scope_cwd("/repo/app", &SessionsScope::Local(Some(set.clone()))),
        Some(json!(set))
    );
    assert_eq!(
        scope_cwd(
            "/repo/app",
            &SessionsScope::Local(Some(vec!["/repo/app".to_owned()]))
        ),
        Some(json!(["/repo/app"]))
    );
    assert_eq!(scope_cwd("/repo/app", &SessionsScope::All), None);
}

#[cfg(unix)]
#[tokio::test]
async fn a_home_tool_mode_read_reports_the_saved_choice() {
    let features: Vec<&str> = TEST_FEATURES
        .iter()
        .copied()
        .chain(["session.tool_mode.codemode"])
        .collect();
    let (mut worker, updates, _sent) = test_worker(&features).await;
    assert_eq!(
        crate::ui::config::write(&worker.options.home, "tool_mode", "codemode".into()),
        None
    );
    worker
        .command(Command::ReadToolMode)
        .await
        .expect("the command is handled");
    match updates.recv().expect("an update") {
        Update::ToolMode {
            mode,
            effective,
            available,
            saved,
        } => {
            assert_eq!(mode, "codemode");
            assert_eq!(effective, "codemode");
            assert_eq!(available, vec!["normal".to_owned(), "codemode".to_owned()]);
            assert!(!saved, "a read does not rewrite the client's memory");
        }
        _ => panic!("the tool mode is reported"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_home_tool_mode_command_saves_before_acknowledging() {
    let (mut worker, updates, sent) = test_worker(&TEST_FEATURES).await;
    worker
        .command(Command::SetToolMode {
            mode: "shell".into(),
            session: Origin::Home,
        })
        .await
        .expect("the command is handled");
    assert_eq!(
        crate::client::configure::saved_tool_mode(&worker.options.home),
        Some("shell".to_owned()),
        "the command saves before it acknowledges"
    );
    match updates.recv().expect("an update") {
        Update::ToolMode {
            mode,
            effective,
            available,
            saved,
        } => {
            assert_eq!(mode, "shell");
            assert_eq!(effective, "shell");
            assert_eq!(available, vec!["normal".to_owned()]);
            assert!(!saved, "the host already saved the choice");
        }
        _ => panic!("the tool mode is echoed"),
    }
    assert!(
        sent.lock().unwrap().is_empty(),
        "no Session means no session.tool_mode request"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_home_tool_mode_save_failure_is_not_acknowledged() {
    let (mut worker, updates, sent) = test_worker(&TEST_FEATURES).await;
    std::fs::write(worker.options.home.join("config.json"), "{").unwrap();
    worker
        .command(Command::SetToolMode {
            mode: "shell".into(),
            session: Origin::Home,
        })
        .await
        .expect("the command is handled");
    match updates.recv().expect("a notice") {
        Update::Notice(text) => assert!(
            text.contains("Tool mode not saved"),
            "the failure is named: {text}"
        ),
        _ => panic!("the failure is reported as a notice"),
    }
    assert!(
        sent.lock().unwrap().is_empty(),
        "no Session means no session.tool_mode request"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_home_tool_mode_command_does_not_reach_a_just_attached_session() {
    let (mut worker, updates, sent) = test_worker(&TEST_FEATURES).await;
    worker.session_id = "s2".into();
    let command = Command::SetToolMode {
        mode: "codemode".into(),
        session: Origin::Home,
    };
    assert!(
        worker.typed_command(command).is_none(),
        "the stale Home command is cancelled"
    );
    match updates.recv().expect("a notice") {
        Update::Notice(text) => assert!(
            text.contains("session moved before the tool mode change"),
            "the cancellation is named: {text}"
        ),
        _ => panic!("the cancellation is reported as a notice"),
    }
    assert!(
        sent.lock().unwrap().is_empty(),
        "no session.tool_mode.update reaches the attached Session"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_lagged_main_session_reattaches_in_place_without_switching() {
    let (mut worker, updates, sent) = test_worker(&TEST_FEATURES).await;
    worker.session_id = "s1".into();
    worker.focus = "main".into();
    worker.default_branch = "main".into();
    worker.discover_branch("main");
    worker.task_history.get_mut("main").unwrap().done = true;
    sent.lock().unwrap().clear();
    worker.resync_session().await.expect("the session resyncs");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if sent.lock().unwrap().iter().any(|request| {
                request["method"] == "session.history" && request["params"]["sessionId"] == "s1"
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the resync refetches the transcript window");
    let requests = sent.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .any(|request| request["method"] == "session.attach"
                && request["params"]["sessionId"] == "s1"),
        "the resync re-attaches the same Session: {requests:?}"
    );
    assert_eq!(worker.session_id, "s1");
    assert_eq!(worker.focus, "main");
    assert_eq!(worker.default_branch, "main");
    let updates: Vec<_> = updates.try_iter().collect();
    assert!(
        updates
            .iter()
            .all(|update| !matches!(update, Update::Switched { .. })),
        "an in-place resync never switches the Session or clears the draft"
    );
    worker
        .message(Message::Notice {
            method: "approval.request".into(),
            params: json!({
                "sessionId":"s1","branchId":"main","requestId":"r1",
                "call":{"name":"confirm","input":{}},"reason":"needs approval"
            }),
        })
        .await
        .expect("a replayed approval is applied");
    assert_eq!(worker.projection.approvals().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn open_line_negotiates_title_feature_and_projects_reply_title() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for offers_title in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let endpoint = home.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let options =
            Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
                .unwrap();
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = std::sync::Arc::clone(&sent);
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let mut next_id = 1u64;
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                    return;
                };
                let method = request["method"].as_str().unwrap_or("");
                let reply = match method {
                    "hello" => {
                        let mut features = TEST_FEATURES.to_vec();
                        features.extend([
                            "session.attach",
                            "session.branches",
                            "session.branch_create",
                        ]);
                        if offers_title {
                            features.push(crate::model::session::BRANCH_CREATE_TITLE_FEATURE);
                        }
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "instanceId":"title-test","serverVersion":"test","protocolVersion":4,
                            "features":features,"daemonProfile":{"kind":"product"}
                        }})
                    }
                    "session.attach" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "sequence":5,"model":{"providerId":"test","modelId":"test"}
                    }}),
                    "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "defaultBranchId":"main",
                        "branches":[{"branchId":"main","state":"open","head":5}]
                    }}),
                    "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "events":[],"through":5,"nextAfter":5,"done":true
                    }}),
                    "session.branch_create" => {
                        recorded.lock().unwrap().push(request["params"].clone());
                        let seq = next_id;
                        let branch_id = format!("b-{seq}");
                        next_id += 1;
                        let branch = if offers_title {
                            match seq {
                                1 => json!({
                                    "branchId": branch_id,
                                    "parentBranchId": request["params"]["parentBranchId"],
                                    "branchPoint": request["params"]["at"],
                                    "title": "Server canonical title",
                                }),
                                2 => json!({
                                    "branchId": branch_id,
                                    "parentBranchId": request["params"]["parentBranchId"],
                                    "branchPoint": request["params"]["at"],
                                    "title": "Server generated title",
                                }),
                                3 => json!({
                                    "branchId": branch_id,
                                }),
                                _ => json!({
                                    "branchId": branch_id,
                                    "title": "   ",
                                }),
                            }
                        } else {
                            json!({
                                "branchId": branch_id,
                            })
                        };
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "branch": branch,
                            "warnings": []
                        }})
                    }
                    _ => continue,
                };
                if writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        let client = Client::connect(&dim_client::ConnectionConfig {
            endpoint,
            server: dim_client::Server {
                program: std::env::current_exe().unwrap(),
                embedded: false,
            },
            profile: None,
            client_kind: "cli",
            client_name: "dim-cli-test",
            protocol_version: 4,
        })
        .await
        .unwrap();
        let (updates, receiver) = mpsc::channel();
        let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());
        worker
            .attach("s1".into(), SwitchKind::Resumed, true)
            .await
            .unwrap();
        let drain_snapshots = || {
            receiver
                .try_iter()
                .filter_map(|update| match update {
                    Update::Snapshot(view) => Some(*view),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let initial = drain_snapshots().pop().expect("attach publishes snapshot");
        assert_eq!(initial.branch_create_title, offers_title);

        worker
            .command(Command::OpenLine {
                session_id: "s1".into(),
                projection_id: worker.projection_id,
                parent: "main".into(),
                at: 5,
                prompt: "Compare two parser versions.\nReport the first differing token.".into(),
                title: Some("Requested title".into()),
            })
            .await
            .unwrap();
        let first = drain_snapshots()
            .into_iter()
            .next()
            .expect("first open publishes a snapshot immediately");
        let first_side = first.side.as_ref().expect("first side panel");
        assert_eq!(first_side.id, "b-1");
        assert_eq!(first_side.purpose, "Compare two parser versions.");
        let first_line = first
            .lines
            .iter()
            .find(|line| line.id == "b-1")
            .expect("first line in directory snapshot");
        assert_eq!(first_line.parent.as_deref(), Some("main"));
        assert_eq!(first_line.branch_point, Some(5));
        if offers_title {
            assert_eq!(first_side.title.as_deref(), Some("Server canonical title"));
            assert_eq!(first_line.title.as_deref(), Some("Server canonical title"));
        } else {
            assert_eq!(first_side.title, None);
            assert_eq!(first_side.label(), Some("Compare two parser versions."));
            assert_eq!(first_line.title, None);
            assert_eq!(first_line.label(), Some("Compare two parser versions."));
        }

        worker
            .command(Command::OpenLine {
                session_id: "s1".into(),
                projection_id: worker.projection_id,
                parent: "main".into(),
                at: 5,
                prompt: "Verify fixtures\nsecond line".into(),
                title: None,
            })
            .await
            .unwrap();
        let second = drain_snapshots()
            .into_iter()
            .next()
            .expect("second open publishes a snapshot immediately");
        let second_side = second.side.as_ref().expect("second side panel");
        assert_eq!(second_side.id, "b-2");
        assert_eq!(second_side.purpose, "Verify fixtures");
        let second_line = second
            .lines
            .iter()
            .find(|line| line.id == "b-2")
            .expect("second line in directory snapshot");
        assert_eq!(second_line.parent.as_deref(), Some("main"));
        assert_eq!(second_line.branch_point, Some(5));
        if offers_title {
            assert_eq!(second_side.title.as_deref(), Some("Server generated title"));
            assert_eq!(second_line.title.as_deref(), Some("Server generated title"));
        } else {
            assert_eq!(second_side.title, None);
            assert_eq!(second_side.label(), Some("Verify fixtures"));
            assert_eq!(second_line.title, None);
            assert_eq!(second_line.label(), Some("Verify fixtures"));
        }

        if offers_title {
            worker
                .command(Command::OpenLine {
                    session_id: "s1".into(),
                    projection_id: worker.projection_id,
                    parent: "main".into(),
                    at: 5,
                    prompt: "Missing reply fields".into(),
                    title: Some("Client fallback title".into()),
                })
                .await
                .unwrap();
            let third = drain_snapshots()
                .into_iter()
                .next()
                .expect("third open publishes a snapshot immediately");
            let third_side = third.side.as_ref().expect("third side panel");
            let third_line = third
                .lines
                .iter()
                .find(|line| line.id == "b-3")
                .expect("third line in directory snapshot");
            assert_eq!(third_side.title.as_deref(), Some("Client fallback title"));
            assert_eq!(third_line.title.as_deref(), Some("Client fallback title"));
            assert_eq!(third_line.parent.as_deref(), Some("main"));
            assert_eq!(third_line.branch_point, Some(5));

            worker
                .command(Command::OpenLine {
                    session_id: "s1".into(),
                    projection_id: worker.projection_id,
                    parent: "main".into(),
                    at: 5,
                    prompt: "Whitespace reply title".into(),
                    title: Some("Blank reply fallback".into()),
                })
                .await
                .unwrap();
            let fourth = drain_snapshots()
                .into_iter()
                .next()
                .expect("fourth open publishes a snapshot immediately");
            let fourth_side = fourth.side.as_ref().expect("fourth side panel");
            assert_eq!(fourth_side.title.as_deref(), Some("Blank reply fallback"));
        }

        let requests = sent.lock().unwrap().clone();
        assert_eq!(requests.len(), if offers_title { 4 } else { 2 });
        assert_eq!(
            requests[0]["prompt"],
            json!("Compare two parser versions.\nReport the first differing token.")
        );
        if offers_title {
            assert_eq!(requests[0]["title"], json!("Requested title"));
        } else {
            assert!(
                requests[0].get("title").is_none(),
                "title must be omitted when server does not advertise the feature: {}",
                requests[0]
            );
        }
        assert!(
            requests[1].get("title").is_none(),
            "None title must be omitted on the wire: {}",
            requests[1]
        );

        drop(worker);
        server.await.unwrap();
        drop(home);
    }
}

#[test]
fn isolation_update_document_preserves_configured_strict_and_env_across_save_and_reset() {
    let read = json!({
        "revision": "r1",
        "document": {
            "sandbox": true,
            "network": true,
            "strict": true,
            "env": ["DIM_OPTIN_VAR"]
        }
    });
    let preserved = execution_preserved(&read);
    assert!(preserved.strict);
    assert_eq!(preserved.env, vec!["DIM_OPTIN_VAR".to_string()]);
    assert_eq!(
        isolation_update_document(true, false, Some(&preserved)),
        json!({
            "sandbox": true,
            "network": false,
            "strict": true,
            "env": ["DIM_OPTIN_VAR"]
        })
    );
    assert_eq!(
        isolation_update_document(false, false, Some(&preserved)),
        json!({
            "sandbox": false,
            "network": false,
            "strict": true,
            "env": ["DIM_OPTIN_VAR"]
        })
    );
    assert_eq!(
        isolation_update_document(true, false, Some(&PreservedExecution::default())),
        json!({"sandbox": true, "network": false})
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cycling_skips_auto_review_on_a_server_without_it() {
    use dim_agent_types::PermissionPreset;

    let features = [&TEST_FEATURES[..], &["settings.read", "settings.update"]].concat();
    let (mut worker, updates, _) = test_worker(&features).await;
    worker.session_id.clear();
    worker.options.permission = Some(PermissionPreset::WorkspaceWrite);
    worker.open().await.expect("the client opens at home");
    worker
        .command(Command::SetPermission {
            change: permission::PresetSelection::Next,
            session: Origin::Home,
            line: String::new(),
        })
        .await
        .expect("the command is handled");
    let updates: Vec<_> = updates.try_iter().collect();
    assert!(
        updates
            .iter()
            .any(|update| matches!(update, Update::AutoReviewSupported(false)))
    );
    assert!(updates.iter().any(|update| matches!(
        update,
        Update::PermissionSelected(PermissionPreset::FullAccess)
    )));
}

#[cfg(unix)]
#[tokio::test]
async fn cold_isolation_save_aborts_when_fallback_read_fails() {
    let (mut worker, updates, sent) = test_worker(&TEST_FEATURES).await;
    sent.lock().unwrap().clear();

    worker
        .command(Command::SaveIsolation {
            expected_revision: "r1".into(),
            sandbox: true,
            network: false,
        })
        .await
        .expect("the command is handled");

    let requests = sent.lock().unwrap().clone();
    assert!(
        requests.iter().any(|r| r["method"] == "settings.read"),
        "fallback read is attempted: {requests:?}"
    );
    assert!(
        !requests.iter().any(|r| r["method"] == "settings.update"),
        "settings.update must not run when fallback read fails: {requests:?}"
    );
    let update = updates
        .try_iter()
        .find(|u| matches!(u, Update::Isolation(_)))
        .expect("isolation error update is sent");
    assert!(matches!(update, Update::Isolation(Err(_))));
}

#[cfg(unix)]
#[tokio::test]
async fn save_isolation_refreshes_backend_status_for_both_network_toggles() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let mut revision = 1usize;
        let mut sandbox = true;
        let mut network = false;
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(method.clone());
            let reply = match method.as_str() {
                "hello" => {
                    let mut features = TEST_FEATURES.to_vec();
                    features.extend(["settings.read", "settings.update", "host.execution.backend"]);
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"backend-refresh","serverVersion":"test","protocolVersion":4,
                        "features":features,"daemonProfile":{"kind":"product"}
                    }})
                }
                "settings.read" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "revision": format!("r{revision}"),
                    "document": {"sandbox": sandbox, "network": network}
                }}),
                "settings.update" => {
                    revision += 1;
                    sandbox = request["params"]["document"]["sandbox"]
                        .as_bool()
                        .unwrap_or(sandbox);
                    network = request["params"]["document"]["network"]
                        .as_bool()
                        .unwrap_or(network);
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "revision": format!("r{revision}"),
                        "document": {"sandbox": sandbox, "network": network}
                    }})
                }
                "host.execution.backend" => {
                    let result = if network {
                        json!({"available": true, "strictWorkspace": false})
                    } else {
                        json!({
                            "available": false,
                            "strictWorkspace": false,
                            "reason": "offline --unshare-net probe failed"
                        })
                    };
                    json!({"jsonrpc":"2.0","id":request["id"],"result": result})
                }
                _ => continue,
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates_tx, updates_rx) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates_tx, rutis::Ctx::root().unwrap());

    worker
        .command(Command::ReadIsolation)
        .await
        .expect("read isolation handled");
    let initial: Vec<_> = updates_rx.try_iter().collect();
    assert!(initial.iter().any(|update| matches!(
        update,
        Update::IsolationBackend(Ok(SandboxBackend {
            unavailable: Some(reason),
            ..
        })) if reason.contains("--unshare-net")
    )));
    sent.lock().unwrap().clear();

    worker
        .command(Command::SaveIsolation {
            expected_revision: "r1".into(),
            sandbox: true,
            network: true,
        })
        .await
        .expect("network-on save handled");
    let methods = sent.lock().unwrap().clone();
    assert_eq!(methods, ["settings.update", "host.execution.backend"]);
    let online_updates: Vec<_> = updates_rx.try_iter().collect();
    assert!(matches!(
        online_updates.as_slice(),
        [
            Update::IsolationBackend(Ok(SandboxBackend {
                unavailable: None,
                write_only: None,
                strict_workspace: Some(false),
            })),
            Update::Isolation(Ok(ExecutionSnapshot {
                sandbox: true,
                network: true,
                ..
            })),
        ]
    ));
    sent.lock().unwrap().clear();

    worker
        .command(Command::SaveIsolation {
            expected_revision: "r2".into(),
            sandbox: true,
            network: false,
        })
        .await
        .expect("network-off save handled");
    let methods = sent.lock().unwrap().clone();
    assert_eq!(methods, ["settings.update", "host.execution.backend"]);
    let offline_updates: Vec<_> = updates_rx.try_iter().collect();
    assert!(matches!(
        offline_updates.as_slice(),
        [
            Update::IsolationBackend(Ok(SandboxBackend {
                unavailable: Some(reason),
                write_only: None,
                strict_workspace: Some(false),
            })),
            Update::Isolation(Ok(ExecutionSnapshot {
                sandbox: true,
                network: false,
                ..
            })),
        ] if reason.contains("--unshare-net")
    ));

    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn preview_model_with_e2b_flag_never_provisions_or_sends_envs() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options = Options::parse(
        [
            "--home".into(),
            home.path().to_str().unwrap().to_owned(),
            "--env".into(),
            "e2b".into(),
        ]
        .into_iter(),
    )
    .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(request.clone());
            let reply = match method.as_str() {
                "hello" => {
                    let mut features = TEST_FEATURES.to_vec();
                    features.extend([
                        "session.create.envs",
                        "session.model.preview",
                        "environments.e2b.connect",
                        "environments.e2b.disconnect",
                    ]);
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"preview-env","serverVersion":"test","protocolVersion":4,
                        "features":features,"daemonProfile":{"kind":"product"}
                    }})
                }
                "session.model.preview" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "model":{"providerId":"test","modelId":"preview-model"}
                }}),
                _ => continue,
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates, _receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());
    worker
        .preview_model(Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    let requests = sent.lock().unwrap().clone();
    assert!(
        !requests
            .iter()
            .any(|r| r["method"] == "environments.e2b.connect"),
        "preview must never provision E2B sandboxes: {requests:?}"
    );
    let preview_req = requests
        .iter()
        .find(|r| r["method"] == "session.model.preview")
        .expect("preview sent");
    assert!(preview_req["params"].get("envs").is_none(), "{preview_req}");
    assert!(
        preview_req["params"].get("defaultEnv").is_none(),
        "{preview_req}"
    );
    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn e2b_session_create_and_attach_delegate_provisioning_to_server() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options = Options::parse(
        [
            "--home".into(),
            home.path().to_str().unwrap().to_owned(),
            "--env".into(),
            "e2b".into(),
            "--env".into(),
            "e2b".into(),
        ]
        .into_iter(),
    )
    .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(request.clone());
            let reply = match method.as_str() {
                "hello" => {
                    let mut features = TEST_FEATURES.to_vec();
                    features.extend([
                        "session.create.envs",
                        "session.env.provision.e2b",
                        "session.methods",
                        "environments.list",
                    ]);
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"e2b-server-provision","serverVersion":"test","protocolVersion":4,
                        "features":features,"daemonProfile":{"kind":"product"}
                    }})
                }
                "environments.list" => json!({
                    "jsonrpc":"2.0","id":request["id"],"result":{"environments":[]}
                }),
                "session.create" => json!({
                    "jsonrpc":"2.0","id":request["id"],
                    "error":{"code":-32602,"message":"invalid model"}
                }),
                "session.env.attach" => json!({
                    "jsonrpc":"2.0","id":request["id"],"result":{
                        "envs":[
                            {"target":"local","cwd":"/tmp","online":true},
                            {"target":"e2b-server01","cwd":"/srv/work","online":true}
                        ],
                        "defaultEnv":"e2b-server01"
                    }
                }),
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates, _receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());

    assert!(worker.start_session().await.is_err());
    {
        let requests = sent.lock().unwrap().clone();
        assert!(
            !requests
                .iter()
                .any(|r| r["method"] == "environments.e2b.connect"
                    || r["method"] == "environments.e2b.disconnect"),
            "client must delegate E2B provisioning to session.create without standalone connect/disconnect: {requests:?}"
        );
        let create = requests
            .iter()
            .find(|r| r["method"] == "session.create")
            .expect("create called");
        let envs = create["params"]["envs"].as_array().unwrap();
        assert_eq!(envs.len(), 2);
        assert_eq!(envs[0]["provision"], "e2b");
        assert_eq!(envs[0]["owner"], true);
        assert_eq!(envs[1]["provision"], "e2b");
        assert_eq!(envs[1]["owner"], true);
        assert_eq!(create["params"]["defaultEnv"], envs[0]["target"]);
    }

    sent.lock().unwrap().clear();
    worker.session_id = "s-live".into();
    worker.methods.insert("session.env.get".into());
    worker.methods.insert("session.env.attach".into());
    worker
        .command(Command::EnvConnectE2b { make_default: true })
        .await
        .unwrap();
    {
        let requests = sent.lock().unwrap().clone();
        assert!(
            !requests
                .iter()
                .any(|r| r["method"] == "environments.e2b.connect"
                    || r["method"] == "environments.e2b.disconnect"),
            "client must delegate live E2B attach provisioning to session.env.attach: {requests:?}"
        );
        let attach = requests
            .iter()
            .find(|r| r["method"] == "session.env.attach")
            .expect("attach called");
        assert_eq!(attach["params"]["sessionId"], "s-live");
        assert_eq!(attach["params"]["provision"], "e2b");
        assert_eq!(attach["params"]["makeDefault"], true);
        assert_eq!(attach["params"]["owner"], true);
        assert!(attach["params"].get("target").is_none());
    }

    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn approval_grant_gate_and_cursor_reconnect_env_refresh() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let offer_env_get = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_offer_env_get = std::sync::Arc::clone(&offer_env_get);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(request.clone());
            let reply = match method.as_str() {
                "hello" => {
                    let mut features = TEST_FEATURES.to_vec();
                    features.extend([
                        "session.attach",
                        "session.create.envs",
                        "session.methods",
                        "session.branches",
                    ]);
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"grant-reconnect","serverVersion":"test","protocolVersion":4,
                        "features":features,"daemonProfile":{"kind":"product"}
                    }})
                }
                "session.methods" => {
                    let methods = if server_offer_env_get.load(std::sync::atomic::Ordering::SeqCst)
                    {
                        json!([
                            {"name":"session.env.get","mutating":false}
                        ])
                    } else {
                        json!([
                            {"name":"session.goal.get","mutating":false}
                        ])
                    };
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{"methods":methods}})
                }
                "session.attach" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "sequence":5,"cwd":"/tmp","model":{"providerId":"test","modelId":"test"}
                }}),
                "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "defaultBranchId":"main",
                    "branches":[{"branchId":"main","state":"open","head":5}]
                }}),
                "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "events":[],"through":5,"nextAfter":5,"done":true
                }}),
                "session.env.get" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "envs":[
                        {"target":"local","cwd":"/tmp","online":true},
                        {"target":"e2b-9","cwd":"/home/user","online":false}
                    ],
                    "defaultEnv":"e2b-9"
                }}),
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{"ok":true}}),
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());

    worker
        .attach("s0".into(), SwitchKind::New, false)
        .await
        .unwrap();
    worker
        .attach("s1".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    worker.cursors.insert("main".into(), 5);
    worker.reattach_after_reconnect(true).await.unwrap();
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "session.env.get"),
        "session.env.get must not be called when omitted from session.methods: {:?}",
        sent.lock().unwrap()
    );
    let saw_some_without_method = receiver
        .try_iter()
        .any(|u| matches!(u, Update::SessionEnvironments(Some(_))));
    assert!(!saw_some_without_method);

    sent.lock().unwrap().clear();
    offer_env_get.store(true, std::sync::atomic::Ordering::SeqCst);
    worker
        .attach("s2".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    let switch_envs = receiver.try_iter().find_map(|u| match u {
        Update::SessionEnvironments(Some(envs)) => Some(envs),
        _ => None,
    });
    assert_eq!(
        switch_envs
            .expect("switch must fetch session envs when session.env.get is advertised")
            .default_env,
        "e2b-9"
    );
    assert_eq!(
        sent.lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "session.env.get")
            .count(),
        1,
        "attach/switch should fetch session.env.get once"
    );

    sent.lock().unwrap().clear();
    worker.cursors.insert("main".into(), 5);
    worker.reattach_after_reconnect(true).await.unwrap();
    let refreshed_envs = receiver.try_iter().find_map(|u| match u {
        Update::SessionEnvironments(Some(envs)) => Some(envs),
        _ => None,
    });
    let refreshed_envs = refreshed_envs.expect("cursor reconnect must refresh session envs");
    assert_eq!(refreshed_envs.default_env, "e2b-9");

    let push_approval = |worker: &mut Worker, id: &str, env: Option<&str>| {
        worker
            .projection
            .add_approval(crate::model::view::ApprovalView {
                member: None,
                request_id: id.into(),
                branch_id: "main".into(),
                reason: "write outside workspace".into(),
                tool_name: "write".into(),
                tool_input: json!({"path": "/tmp/target.txt"}),
                always: None,
                env: env.map(str::to_owned),
                grant: None,
            });
    };

    sent.lock().unwrap().clear();
    push_approval(&mut worker, "req-remote", Some("e2b-9"));
    worker
        .command(Command::Approval {
            request_id: "req-remote".into(),
            branch_id: "main".into(),
            allow: true,
            remember: false,
            grant: Some(crate::model::session::GrantRequest {
                path: "/tmp/target.txt".into(),
                kind: "file".into(),
                mode: "write".into(),
                scope: crate::model::session::GrantScope::Session,
            }),
        })
        .await
        .unwrap();
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "session.grants.add"),
        "remote approval must never call session.grants.add"
    );
    assert!(
        sent.lock().unwrap().iter().any(|r| {
            r["method"] == "approval.respond"
                && r["params"]["requestId"] == "req-remote"
                && r["params"].get("grantScope").is_none()
        }),
        "remote approval must omit grantScope on approval.respond"
    );

    sent.lock().unwrap().clear();
    push_approval(&mut worker, "req-unverified", None);
    worker
        .command(Command::Approval {
            request_id: "req-unverified".into(),
            branch_id: "main".into(),
            allow: true,
            remember: false,
            grant: Some(crate::model::session::GrantRequest {
                path: "/tmp/target.txt".into(),
                kind: "file".into(),
                mode: "write".into(),
                scope: crate::model::session::GrantScope::Session,
            }),
        })
        .await
        .unwrap();
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "session.grants.add"),
        "unverified approval when envs supported must never call session.grants.add"
    );
    assert!(
        sent.lock().unwrap().iter().any(|r| {
            r["method"] == "approval.respond"
                && r["params"]["requestId"] == "req-unverified"
                && r["params"].get("grantScope").is_none()
        }),
        "unverified approval when envs supported must omit grantScope on approval.respond"
    );

    sent.lock().unwrap().clear();
    push_approval(&mut worker, "req-local", Some("local"));
    worker
        .command(Command::Approval {
            request_id: "req-local".into(),
            branch_id: "main".into(),
            allow: true,
            remember: false,
            grant: Some(crate::model::session::GrantRequest {
                path: "/tmp/target.txt".into(),
                kind: "file".into(),
                mode: "write".into(),
                scope: crate::model::session::GrantScope::Session,
            }),
        })
        .await
        .unwrap();
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "session.grants.add"),
        "verified local file approval must bind grant through approval.respond instead of pre-writing session.grants.add"
    );
    assert!(
        sent.lock().unwrap().iter().any(|r| {
            r["method"] == "approval.respond"
                && r["params"]["requestId"] == "req-local"
                && r["params"]["grantScope"] == "session"
        }),
        "verified local file approval must send grantScope=session on approval.respond"
    );

    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
async fn drain_model_cycle(worker: &mut Worker) {
    while worker.model_cycle.is_some() {
        let message = worker.client.next().await.unwrap();
        worker.message(message).await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn model_cycling_wraps_skips_unselectable_preserves_default_and_handles_edge_cases() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let catalog_mode = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let server_mode = std::sync::Arc::clone(&catalog_mode);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let plain_caps = serde_json::to_value(dim_agent_types::CatalogCapabilities::with_limits(
            128_000, 16_384,
        ))
        .unwrap();
        let mut reasoning_caps = plain_caps.clone();
        reasoning_caps["reasoning"] = json!(true);
        let row = |provider_id: &str,
                   model_id: &str,
                   disabled: bool,
                   unavailable: Option<&str>,
                   saved_effort: Option<&str>,
                   default_effort: Option<&str>| {
            let metadata = default_effort.map(|default| {
                json!({"reasoning":{"supported":true,"effort":default,"effortOptions":["low","medium","high"]}})
            });
            let prefs = match saved_effort {
                Some(effort) => json!({"reasoningEffort": effort}),
                None => json!({}),
            };
            json!({
                "providerId": provider_id,
                "providerName": provider_id,
                "version": 1,
                "disabled": disabled,
                "preferences": prefs,
                "model": {
                    "id": model_id,
                    "name": model_id,
                    "unavailableReason": unavailable,
                    "capabilities": if metadata.is_some() { reasoning_caps.clone() } else { plain_caps.clone() },
                    "metadata": metadata,
                }
            })
        };
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(request.clone());
            let reply = match method.as_str() {
                "hello" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "instanceId":"cycle-test","serverVersion":"test","protocolVersion":4,
                    "features":TEST_FEATURES,"daemonProfile":{"kind":"product"}
                }}),
                "provider.models.query" => {
                    let mode = server_mode.load(std::sync::atomic::Ordering::SeqCst);
                    let provider_filter = request["params"]["providerId"].as_str();
                    let model_filter = request["params"]["modelId"].as_str();
                    let after = request["params"]["after"]["modelId"].as_str();
                    let result = if let (Some(provider_id), Some(model_id)) =
                        (provider_filter, model_filter)
                    {
                        let matched = match (mode, provider_id, model_id) {
                            (0 | 3, "p1", "alpha") => {
                                Some(row("p1", "alpha", false, None, Some("low"), Some("medium")))
                            }
                            (0, "p1", "disabled-mid") => {
                                Some(row("p1", "disabled-mid", true, None, None, None))
                            }
                            (0, "p2", "beta") => {
                                Some(row("p2", "beta", false, None, Some("high"), Some("medium")))
                            }
                            (0 | 3, "p2", "gamma") => {
                                Some(row("p2", "gamma", false, None, None, Some("medium")))
                            }
                            _ => None,
                        };
                        json!({
                            "models": matched.into_iter().collect::<Vec<_>>(),
                            "next": null,
                            "empty": [],
                        })
                    } else {
                        match (mode, after) {
                            (0, None) => json!({
                                "models": [
                                    row("p1", "alpha", false, None, Some("low"), Some("medium")),
                                    row("p1", "disabled-mid", true, None, None, None),
                                    row("p1", "unavail-mid", false, Some("provider_unavailable"), None, None),
                                ],
                                "next": {"providerId":"p1","modelId":"unavail-mid"},
                                "empty": [],
                            }),
                            (0, Some("unavail-mid")) => json!({
                                "models": [
                                    row("p1", "only-unavail", false, Some("limits_undeclared"), None, None),
                                ],
                                "next": {"providerId":"p1","modelId":"only-unavail"},
                                "empty": [],
                            }),
                            (0, Some("only-unavail")) => json!({
                                "models": [
                                    row("p2", "beta", false, None, Some("high"), Some("medium")),
                                    row("p2", "gamma", false, None, None, Some("medium")),
                                ],
                                "next": null,
                                "empty": [],
                            }),
                            (1, None) => json!({
                                "models": [
                                    row("p1", "solo", false, None, None, None),
                                    row("p1", "disabled", true, None, None, None),
                                ],
                                "next": null,
                                "empty": [],
                            }),
                            (3, _) => panic!(
                                "10k-model catalog must not be walked when a 2-item shortlist resolves"
                            ),
                            _ => json!({
                                "models": [
                                    row("p1", "disabled", true, None, None, None),
                                ],
                                "next": null,
                                "empty": [],
                            }),
                        }
                    };
                    json!({"jsonrpc":"2.0","id":request["id"],"result":result})
                }
                "session.model.update" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "outcome":"adopted",
                    "model":{
                        "providerId": request["params"]["providerId"],
                        "modelId": request["params"]["modelId"],
                    }
                }}),
                "provider.selection" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "selection": {"version": 1}
                }}),
                "provider.select" => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());

    worker.preview = Some(Configuration {
        catalog_provider_id: None,
        provider_id: "p1".into(),
        model_id: "alpha".into(),
        capability_snapshot: None,
        model_preferences: None,
        auto_compact_window: None,
        auto_compact_window_explicit: false,
    });
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let pending_updates: Vec<_> = receiver.try_iter().collect();
    let ready = pending_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("pending cycle sends Ready");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "beta")
    );
    assert_eq!(
        ready
            .model_preferences
            .as_ref()
            .and_then(|prefs| prefs.reasoning_effort.as_deref()),
        Some("high")
    );
    assert!(pending_updates.iter().any(|update| matches!(
        update,
        Update::ModelCycled(ModelCycleNotice::Switched { configuration: config, .. })
            if config.provider_id == "p2" && config.model_id == "beta"
    )));
    assert!(
        !sent.lock().unwrap().iter().any(|r| {
            matches!(
                r["method"].as_str(),
                Some("session.model.update" | "provider.select" | "provider.selection")
            )
        }),
        "pending cycle before session creation must not call session.model.update or provider.select"
    );

    sent.lock().unwrap().clear();
    worker.session_id = "s-active".into();
    worker.focus = "main".into();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let active_updates: Vec<_> = receiver.try_iter().collect();
    let ready = active_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("active cycle sends Ready");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "gamma")
    );
    assert_eq!(
        ready
            .model_preferences
            .as_ref()
            .and_then(|prefs| prefs.reasoning_effort.as_deref()),
        Some("medium")
    );

    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let wrapped_updates: Vec<_> = receiver.try_iter().collect();
    let ready = wrapped_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("wrap forward sends Ready");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p1", "alpha")
    );
    assert_eq!(
        ready
            .model_preferences
            .as_ref()
            .and_then(|prefs| prefs.reasoning_effort.as_deref()),
        Some("low")
    );

    worker
        .command(Command::CycleModel(ModelCycleDirection::Previous))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let back_updates: Vec<_> = receiver.try_iter().collect();
    let ready = back_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("wrap backward sends Ready");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "gamma")
    );

    assert!(
        !sent.lock().unwrap().iter().any(|r| {
            matches!(
                r["method"].as_str(),
                Some("provider.select" | "provider.selection")
            )
        }),
        "cycling must never overwrite workspace or global default: {:?}",
        sent.lock().unwrap()
    );

    sent.lock().unwrap().clear();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    assert_eq!(
        sent.lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "session.model.update")
            .count(),
        0,
        "three forward steps over 3 models wraps back to current with zero redundant RPCs"
    );
    let burst_updates: Vec<_> = receiver.try_iter().collect();
    assert!(burst_updates.iter().any(|update| matches!(
        update,
        Update::ModelCycled(ModelCycleNotice::Switched { configuration: config, .. })
            if config.provider_id == "p2" && config.model_id == "gamma"
    )));

    sent.lock().unwrap().clear();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let burst_updates: Vec<_> = receiver.try_iter().collect();
    let ready = burst_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("coalesced 2-step burst adopts beta");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "beta")
    );
    assert_eq!(
        sent.lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "session.model.update")
            .count(),
        1,
        "rapid consecutive presses coalesce into one session.model.update"
    );

    catalog_mode.store(3, std::sync::atomic::Ordering::SeqCst);
    sent.lock().unwrap().clear();
    assert_eq!(
        crate::client::configure::config::write(
            &worker.options.home,
            "tuiModelShortlist",
            json!([
                {"providerId": " p2 ", "modelId": " gamma "},
                {"providerId": "   ", "modelId": "alpha"},
                {"providerId": "p1", "modelId": "alpha"},
                {"providerId": "p2", "modelId": "gamma"},
                "ignored-malformed",
            ]),
        ),
        None
    );
    let _ = receiver.try_iter().count();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let query_rpcs: Vec<_> = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["method"] == "provider.models.query")
        .cloned()
        .collect();
    assert_eq!(
        query_rpcs.len(),
        2,
        "2-item shortlist on large catalog must issue only 2 targeted queries: {query_rpcs:?}"
    );
    assert!(query_rpcs.iter().all(|r| {
        r["params"]["providerId"].is_string()
            && r["params"]["modelId"].is_string()
            && r["params"]["selectableOnly"] == json!(true)
            && r["params"]["limit"] == json!(1)
    }));
    let shortlist_updates: Vec<_> = receiver.try_iter().collect();
    let ready = shortlist_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("shortlist cycle from non-shortlisted model selects first shortlisted entry");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "gamma")
    );
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let shortlist_updates: Vec<_> = receiver.try_iter().collect();
    let ready = shortlist_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("shortlist cycle follows shortlist order and trims whitespace");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p1", "alpha")
    );
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let shortlist_updates: Vec<_> = receiver.try_iter().collect();
    let ready = shortlist_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("shortlist cycle wraps within shortlist without visiting non-shortlisted beta");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "gamma")
    );
    worker
        .command(Command::CycleModel(ModelCycleDirection::Previous))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let shortlist_updates: Vec<_> = receiver.try_iter().collect();
    let ready = shortlist_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("shortlist reverse cycle wraps backward within shortlist");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p1", "alpha")
    );

    catalog_mode.store(0, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        crate::client::configure::config::write(
            &worker.options.home,
            "tuiModelShortlist",
            json!([
                {"providerId": "p1", "modelId": "disabled-mid"},
                {"providerId": "p1", "modelId": "missing"},
            ]),
        ),
        None
    );
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let fallback_updates: Vec<_> = receiver.try_iter().collect();
    let ready = fallback_updates
        .iter()
        .find_map(|update| match update {
            Update::Ready(config) => Some(config),
            _ => None,
        })
        .expect("unavailable shortlist falls back to full selectable catalog");
    assert_eq!(
        (ready.provider_id.as_str(), ready.model_id.as_str()),
        ("p2", "beta")
    );
    assert_eq!(
        crate::client::configure::config::remove(&worker.options.home, "tuiModelShortlist"),
        None
    );

    sent.lock().unwrap().clear();
    worker
        .command(Command::SelectModel {
            provider_id: "p1".into(),
            model_id: "alpha".into(),
            reasoning_effort: None,
            label: "p1 / alpha".into(),
        })
        .await
        .unwrap();
    assert!(
        sent.lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "provider.select"),
        "SelectModel from /models must still save the default"
    );

    catalog_mode.store(1, std::sync::atomic::Ordering::SeqCst);
    sent.lock().unwrap().clear();
    worker.model = Some(Configuration {
        catalog_provider_id: None,
        provider_id: "p1".into(),
        model_id: "solo".into(),
        capability_snapshot: None,
        model_preferences: None,
        auto_compact_window: None,
        auto_compact_window_explicit: false,
    });
    let _ = receiver.try_iter().count();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "session.model.update")
    );
    assert!(
        receiver
            .try_iter()
            .any(|update| matches!(update, Update::ModelCycled(ModelCycleNotice::OnlyOne)))
    );

    catalog_mode.store(2, std::sync::atomic::Ordering::SeqCst);
    sent.lock().unwrap().clear();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "session.model.update")
    );
    assert!(
        receiver
            .try_iter()
            .any(|update| matches!(update, Update::ModelCycled(ModelCycleNotice::NoneAvailable)))
    );

    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn model_cycling_targets_focused_branch_independently_of_default_branch() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let caps = serde_json::to_value(dim_agent_types::CatalogCapabilities::with_limits(
            128_000, 16_384,
        ))
        .unwrap();
        let row = |model_id: &str| {
            json!({
                "providerId": "p1",
                "providerName": "p1",
                "version": 1,
                "disabled": false,
                "preferences": {},
                "model": {
                    "id": model_id,
                    "name": model_id,
                    "unavailableReason": null,
                    "capabilities": caps.clone(),
                    "metadata": null,
                }
            })
        };
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(request.clone());
            let reply = match method.as_str() {
                "hello" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "instanceId":"branch-cycle","serverVersion":"test","protocolVersion":4,
                    "features":[
                        "session.create",
                        "session.history",
                        "session.history.latestTurn",
                        "session.input.pending.blockPresence",
                        "session.model.get"
                    ],
                    "daemonProfile":{"kind":"product"}
                }}),
                "session.model.get" => {
                    let branch = request["params"]["branchId"].as_str().unwrap_or("main");
                    let model_id = if branch == "branch-2" {
                        "beta"
                    } else {
                        "alpha"
                    };
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "branchId": branch,
                        "through": 5,
                        "configuration": {
                            "model": {
                                "providerId": "p1",
                                "modelId": model_id,
                            }
                        }
                    }})
                }
                "provider.models.query" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "models": [row("alpha"), row("beta"), row("gamma")],
                    "next": null,
                    "empty": [],
                }}),
                "session.model.update" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "outcome":"adopted",
                    "model":{
                        "providerId": request["params"]["providerId"],
                        "modelId": request["params"]["modelId"],
                    }
                }}),
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());
    worker.session_id = "s-branches".into();
    worker.default_branch = "main".into();
    worker.focus = "main".into();
    let alpha = Configuration {
        catalog_provider_id: None,
        provider_id: "p1".into(),
        model_id: "alpha".into(),
        capability_snapshot: None,
        model_preferences: None,
        auto_compact_window: None,
        auto_compact_window_explicit: false,
    };
    worker.model = Some(alpha.clone());
    worker.line_configurations.insert(
        "main".into(),
        LineConfiguration {
            sequence: 1,
            configuration: alpha,
        },
    );
    worker
        .task_history
        .insert("branch-2".into(), BranchHistory::default());

    worker.focus_line("branch-2".into()).await;
    assert_eq!(worker.focus, "branch-2");
    assert_eq!(
        worker.model.as_ref().map(|m| m.model_id.as_str()),
        Some("alpha")
    );
    let _ = receiver.try_iter().count();

    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let updates: Vec<_> = receiver.try_iter().collect();
    assert!(
        !updates
            .iter()
            .any(|update| matches!(update, Update::Ready(_))),
        "cycling a non-default branch must not overwrite default branch Ready label"
    );
    assert!(updates.iter().any(|update| matches!(
        update,
        Update::ModelCycled(ModelCycleNotice::Switched { configuration: config, .. })
            if config.model_id == "gamma"
    )));
    assert_eq!(
        worker.model.as_ref().map(|m| m.model_id.as_str()),
        Some("alpha"),
        "default branch model must stay alpha"
    );
    assert_eq!(
        worker
            .line_configurations
            .get("branch-2")
            .map(|c| c.configuration.model_id.as_str()),
        Some("gamma")
    );

    worker
        .command(Command::CycleModel(ModelCycleDirection::Previous))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let updates: Vec<_> = receiver.try_iter().collect();
    assert!(updates.iter().any(|update| matches!(
        update,
        Update::ModelCycled(ModelCycleNotice::Switched { configuration: config, .. })
            if config.model_id == "beta"
    )));
    assert_eq!(
        worker.model.as_ref().map(|m| m.model_id.as_str()),
        Some("alpha")
    );
    assert_eq!(
        worker
            .line_configurations
            .get("branch-2")
            .map(|c| c.configuration.model_id.as_str()),
        Some("beta")
    );

    worker.focus_line("main".into()).await;
    let _ = receiver.try_iter().count();
    worker
        .command(Command::CycleModel(ModelCycleDirection::Next))
        .await
        .unwrap();
    drain_model_cycle(&mut worker).await;
    let updates: Vec<_> = receiver.try_iter().collect();
    assert!(
        updates
            .iter()
            .any(|update| matches!(update, Update::Ready(config) if config.model_id == "beta"))
    );
    assert_eq!(
        worker.model.as_ref().map(|m| m.model_id.as_str()),
        Some("beta")
    );
    assert_eq!(
        worker
            .line_configurations
            .get("branch-2")
            .map(|c| c.configuration.model_id.as_str()),
        Some("beta")
    );

    let model_updates: Vec<(String, String)> = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["method"] == "session.model.update")
        .map(|r| {
            (
                r["params"]["branchId"].as_str().unwrap().to_owned(),
                r["params"]["modelId"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        model_updates,
        vec![
            ("branch-2".into(), "gamma".into()),
            ("branch-2".into(), "beta".into()),
            ("main".into(), "beta".into()),
        ]
    );
    assert!(
        sent.lock().unwrap().iter().any(|r| {
            r["method"] == "session.model.get" && r["params"]["branchId"] == "branch-2"
        }),
        "uncached non-default branch must fetch authoritative configuration via session.model.get"
    );
    assert!(
        !sent.lock().unwrap().iter().any(|r| matches!(
            r["method"].as_str(),
            Some("provider.select" | "provider.selection")
        )),
        "cycling across branches must never overwrite saved default"
    );

    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn model_cycling_nonblocking_stop_submit_ordering_and_reconnect_discard() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options = Options::parse(
        [
            "--home".into(),
            home.path().to_str().unwrap().to_owned(),
            "--resume".into(),
            "s-live".into(),
        ]
        .into_iter(),
    )
    .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());

    let methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_methods = std::sync::Arc::clone(&methods);
    let query_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let query_seen_server = std::sync::Arc::clone(&query_seen);
    let query_release = std::sync::Arc::new(tokio::sync::Notify::new());
    let query_release_server = std::sync::Arc::clone(&query_release);
    let stop_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let stop_seen_server = std::sync::Arc::clone(&stop_seen);
    let submit_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let submit_seen_server = std::sync::Arc::clone(&submit_seen);
    let disconnect_on_query = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let disconnect_server = std::sync::Arc::clone(&disconnect_on_query);
    let disconnect_release = std::sync::Arc::new(tokio::sync::Notify::new());
    let disconnect_release_server = std::sync::Arc::clone(&disconnect_release);

    let server = tokio::spawn(async move {
        let caps = serde_json::to_value(dim_agent_types::CatalogCapabilities::with_limits(
            128_000, 16_384,
        ))
        .unwrap();
        let row = |model_id: &str| {
            json!({
                "providerId": "p1",
                "providerName": "p1",
                "version": 1,
                "disabled": false,
                "preferences": {},
                "model": {
                    "id": model_id,
                    "name": model_id,
                    "unavailableReason": null,
                    "capabilities": caps.clone(),
                    "metadata": null,
                }
            })
        };
        for _conn in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (reader, writer) = stream.into_split();
            let writer = std::sync::Arc::new(tokio::sync::Mutex::new(writer));
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                    break;
                };
                let method = request["method"].as_str().unwrap_or("").to_owned();
                recorded_methods.lock().unwrap().push(method.clone());
                if method == "provider.models.query" {
                    query_seen_server.notify_one();
                    if disconnect_server.load(std::sync::atomic::Ordering::SeqCst) {
                        disconnect_release_server.notified().await;
                        drop(writer);
                        break;
                    }
                    let writer_clone = std::sync::Arc::clone(&writer);
                    let release = std::sync::Arc::clone(&query_release_server);
                    let id = request["id"].clone();
                    let reply = json!({"jsonrpc":"2.0","id":id,"result":{
                        "models": [row("alpha"), row("beta")],
                        "next": null,
                        "empty": [],
                    }});
                    tokio::spawn(async move {
                        release.notified().await;
                        let mut guard = writer_clone.lock().await;
                        let _ = guard.write_all(format!("{reply}\n").as_bytes()).await;
                    });
                    continue;
                }
                let reply = match method.as_str() {
                    "hello" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"nonblock-test","serverVersion":"test","protocolVersion":4,
                        "features":[
                            "session.create",
                            "session.attach",
                            "session.branches",
                            "session.methods",
                            "session.history",
                            "session.history.latestTurn",
                            "session.input.pending.blockPresence",
                            "session.model.get",
                            "provider.models.query"
                        ],
                        "daemonProfile":{"kind":"product"}
                    }}),
                    "session.attach" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "sequence":1,
                        "model":{"providerId":"p1","modelId":"alpha"},
                        "cwd":"/tmp"
                    }}),
                    "session.methods" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "methods":[
                            {"name":"session.input.pending","mutating":false},
                            {"name":"session.turn.get","mutating":false}
                        ]
                    }}),
                    "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "defaultBranchId":"main",
                        "branches":[{"branchId":"main","state":"open","head":1}]
                    }}),
                    "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "events":[],"through":1,"nextAfter":1,"done":true
                    }}),
                    "session.input.pending" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "branchId":"main","through":1,"inputs":[],"next":null
                    }}),
                    "session.turn.get" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "branchId":"main","through":1,"turn":null,"output":null
                    }}),
                    "session.stop" => {
                        stop_seen_server.notify_one();
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
                    }
                    "session.model.update" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "outcome":"adopted",
                        "model":{
                            "providerId": request["params"]["providerId"],
                            "modelId": request["params"]["modelId"],
                        }
                    }}),
                    "session.submit" => {
                        submit_seen_server.notify_one();
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"event":{}}})
                    }
                    "account.providers" => json!({"jsonrpc":"2.0","id":request["id"],"result":[]}),
                    _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                };
                let mut guard = writer.lock().await;
                if guard
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (update_tx, update_rx) = mpsc::channel();
    let runner = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let ctx = rutis::Ctx::root().unwrap();
                run(options, client, None, cmd_rx, update_tx, ctx).await;
            });
    });

    async fn wait_update(
        update_rx: &mpsc::Receiver<Update>,
        label: &str,
        predicate: impl Fn(&Update) -> bool,
    ) -> Update {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match update_rx.try_recv() {
                Ok(update) if predicate(&update) => return update,
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for {label}"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("update channel closed before {label}");
                }
            }
        }
    }

    wait_update(
        &update_rx,
        "Ready(alpha)",
        |u| matches!(u, Update::Ready(config) if config.model_id == "alpha"),
    )
    .await;

    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("provider.models.query sent");

    cmd_tx
        .send(Command::Stop {
            session: Origin::Session("s-live".into()),
            line: "main".into(),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), stop_seen.notified())
        .await
        .expect("Stop must execute immediately while catalog read is blocked");

    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-1".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("after cycle".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !methods
            .lock()
            .unwrap()
            .iter()
            .any(|m| m == "session.submit"),
        "Submit must wait for in-flight model cycle before sending"
    );

    query_release.notify_one();
    if tokio::time::timeout(Duration::from_secs(3), submit_seen.notified())
        .await
        .is_err()
    {
        let seen_updates: Vec<String> = update_rx
            .try_iter()
            .map(|u| match u {
                Update::Ready(c) => format!("Ready({}/{})", c.provider_id, c.model_id),
                Update::ModelCycled(ModelCycleNotice::Switched {
                    configuration: c, ..
                }) => {
                    format!("ModelCycled(Switched({}/{}))", c.provider_id, c.model_id)
                }
                Update::ModelCycled(ModelCycleNotice::OnlyOne) => "ModelCycled(OnlyOne)".into(),
                Update::ModelCycled(ModelCycleNotice::NoneAvailable) => {
                    "ModelCycled(NoneAvailable)".into()
                }
                Update::DraftNotSent { message, .. } => format!("DraftNotSent({message})"),
                Update::SubmitNotSent(message) => format!("SubmitNotSent({message})"),
                Update::Notice(message) => format!("Notice({message})"),
                Update::Failed(message) => format!("Failed({message})"),
                Update::Reconnecting => "Reconnecting".into(),
                Update::Reconnected { .. } => "Reconnected".into(),
                _ => "Other".into(),
            })
            .collect();
        panic!(
            "deferred submit did not run after model cycle; methods={:?}; updates={:?}",
            methods.lock().unwrap(),
            seen_updates
        );
    }
    {
        let seq = methods.lock().unwrap();
        let update_pos = seq
            .iter()
            .position(|m| m == "session.model.update")
            .expect("session.model.update sent");
        let submit_pos = seq
            .iter()
            .position(|m| m == "session.submit")
            .expect("session.submit sent");
        assert!(
            update_pos < submit_pos,
            "F2 followed by Submit must adopt model before submitting: {seq:?}"
        );
    }

    methods.lock().unwrap().clear();
    disconnect_on_query.store(true, std::sync::atomic::Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("second provider.models.query sent");
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-2".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("do not replay".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    disconnect_release.notify_one();
    wait_update(&update_rx, "DraftNotSent", |u| {
        matches!(
            u,
            Update::DraftNotSent { parts, message }
                if message == "Reconnecting to App Server"
                    && matches!(parts.as_slice(), [DraftPart::Text(text)] if text == "do not replay")
        )
    })
    .await;
    wait_update(&update_rx, "Reconnected", |u| {
        matches!(u, Update::Reconnected { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !methods
            .lock()
            .unwrap()
            .iter()
            .any(|m| m == "session.submit"),
        "deferred draft must never silently replay after reconnect: {:?}",
        methods.lock().unwrap()
    );

    drop(cmd_tx);
    let _ = tokio::task::spawn_blocking(move || runner.join()).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
}

#[cfg(unix)]
#[tokio::test]
async fn model_cycling_submit_boundary_preserves_order_across_delayed_lookup_and_adopt() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options = Options::parse(
        [
            "--home".into(),
            home.path().to_str().unwrap().to_owned(),
            "--resume".into(),
            "s-live".into(),
        ]
        .into_iter(),
    )
    .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());

    let rpcs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded_rpcs = std::sync::Arc::clone(&rpcs);
    let gate_query = std::sync::Arc::new(AtomicBool::new(false));
    let gate_query_server = std::sync::Arc::clone(&gate_query);
    let query_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let query_seen_server = std::sync::Arc::clone(&query_seen);
    let query_release = std::sync::Arc::new(tokio::sync::Notify::new());
    let query_release_server = std::sync::Arc::clone(&query_release);
    let gate_adopt = std::sync::Arc::new(AtomicBool::new(false));
    let gate_adopt_server = std::sync::Arc::clone(&gate_adopt);
    let adopt_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let adopt_seen_server = std::sync::Arc::clone(&adopt_seen);
    let adopt_release = std::sync::Arc::new(tokio::sync::Notify::new());
    let adopt_release_server = std::sync::Arc::clone(&adopt_release);
    let stop_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let stop_seen_server = std::sync::Arc::clone(&stop_seen);
    let disconnect_on_query = std::sync::Arc::new(AtomicBool::new(false));
    let disconnect_server = std::sync::Arc::clone(&disconnect_on_query);
    let disconnect_release = std::sync::Arc::new(tokio::sync::Notify::new());
    let disconnect_release_server = std::sync::Arc::clone(&disconnect_release);

    let server = tokio::spawn(async move {
        let caps = serde_json::to_value(dim_agent_types::CatalogCapabilities::with_limits(
            128_000, 16_384,
        ))
        .unwrap();
        let row = |model_id: &str| {
            json!({
                "providerId": "p1",
                "providerName": "p1",
                "version": 1,
                "disabled": false,
                "preferences": {},
                "model": {
                    "id": model_id,
                    "name": model_id,
                    "unavailableReason": null,
                    "capabilities": caps.clone(),
                    "metadata": null,
                }
            })
        };
        for _conn in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (reader, writer) = stream.into_split();
            let writer = std::sync::Arc::new(tokio::sync::Mutex::new(writer));
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                    break;
                };
                let method = request["method"].as_str().unwrap_or("").to_owned();
                if method == "provider.models.query" {
                    recorded_rpcs
                        .lock()
                        .unwrap()
                        .push((method.clone(), String::new()));
                    query_seen_server.notify_one();
                    if disconnect_server.load(Ordering::SeqCst) {
                        disconnect_release_server.notified().await;
                        drop(writer);
                        break;
                    }
                    let id = request["id"].clone();
                    let reply = json!({"jsonrpc":"2.0","id":id,"result":{
                        "models": [row("alpha"), row("beta"), row("gamma")],
                        "next": null,
                        "empty": [],
                    }});
                    if gate_query_server.load(Ordering::SeqCst) {
                        let writer_clone = std::sync::Arc::clone(&writer);
                        let release = std::sync::Arc::clone(&query_release_server);
                        tokio::spawn(async move {
                            release.notified().await;
                            let mut guard = writer_clone.lock().await;
                            let _ = guard.write_all(format!("{reply}\n").as_bytes()).await;
                        });
                    } else {
                        let mut guard = writer.lock().await;
                        if guard
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    continue;
                }
                if method == "session.model.update" {
                    let model_id = request["params"]["modelId"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    recorded_rpcs
                        .lock()
                        .unwrap()
                        .push((method.clone(), model_id.clone()));
                    adopt_seen_server.notify_one();
                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "outcome":"adopted",
                        "model":{
                            "providerId": request["params"]["providerId"],
                            "modelId": model_id,
                        }
                    }});
                    if gate_adopt_server.load(Ordering::SeqCst) {
                        let writer_clone = std::sync::Arc::clone(&writer);
                        let release = std::sync::Arc::clone(&adopt_release_server);
                        tokio::spawn(async move {
                            release.notified().await;
                            let mut guard = writer_clone.lock().await;
                            let _ = guard.write_all(format!("{reply}\n").as_bytes()).await;
                        });
                    } else {
                        let mut guard = writer.lock().await;
                        if guard
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    continue;
                }
                let reply = match method.as_str() {
                    "hello" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"boundary-test","serverVersion":"test","protocolVersion":4,
                        "features":[
                            "session.create",
                            "session.attach",
                            "session.branches",
                            "session.methods",
                            "session.history",
                            "session.history.latestTurn",
                            "session.input.pending.blockPresence",
                            "session.model.get",
                            "provider.models.query"
                        ],
                        "daemonProfile":{"kind":"product"}
                    }}),
                    "session.attach" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "sequence":1,
                        "model":{"providerId":"p1","modelId":"alpha"},
                        "cwd":"/tmp"
                    }}),
                    "session.methods" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "methods":[
                            {"name":"session.input.pending","mutating":false},
                            {"name":"session.turn.get","mutating":false}
                        ]
                    }}),
                    "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "defaultBranchId":"main",
                        "branches":[{"branchId":"main","state":"open","head":1}]
                    }}),
                    "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "events":[],"through":1,"nextAfter":1,"done":true
                    }}),
                    "session.input.pending" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "branchId":"main","through":1,"inputs":[],"next":null
                    }}),
                    "session.turn.get" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "branchId":"main","through":1,"turn":null,"output":null
                    }}),
                    "session.stop" => {
                        recorded_rpcs
                            .lock()
                            .unwrap()
                            .push((method.clone(), String::new()));
                        stop_seen_server.notify_one();
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
                    }
                    "session.submit" => {
                        let submission_id = request["params"]["submissionId"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        recorded_rpcs
                            .lock()
                            .unwrap()
                            .push((method.clone(), submission_id));
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"event":{}}})
                    }
                    "account.providers" => json!({"jsonrpc":"2.0","id":request["id"],"result":[]}),
                    _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
                };
                let mut guard = writer.lock().await;
                if guard
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (update_tx, update_rx) = mpsc::channel();
    let runner = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let ctx = rutis::Ctx::root().unwrap();
                run(options, client, None, cmd_rx, update_tx, ctx).await;
            });
    });

    async fn wait_update(
        update_rx: &mpsc::Receiver<Update>,
        label: &str,
        predicate: impl Fn(&Update) -> bool,
    ) -> Update {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match update_rx.try_recv() {
                Ok(update) if predicate(&update) => return update,
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for {label}"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("update channel closed before {label}");
                }
            }
        }
    }

    let ordered_actions = |rpcs: &std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>| {
        rpcs.lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "session.model.update" || m == "session.submit")
            .cloned()
            .collect::<Vec<_>>()
    };

    wait_update(
        &update_rx,
        "Ready(alpha)",
        |u| matches!(u, Update::Ready(config) if config.model_id == "alpha"),
    )
    .await;

    rpcs.lock().unwrap().clear();
    gate_query.store(true, Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("lookup query sent");
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-forward".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("run on beta".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    cmd_tx
        .send(Command::Stop {
            session: Origin::Session("s-live".into()),
            line: "main".into(),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), stop_seen.notified())
        .await
        .expect("Stop must respond immediately while F2 -> Submit -> F2 is pending");
    assert!(
        ordered_actions(&rpcs).is_empty(),
        "no adopt or submit may fire before delayed lookup returns: {:?}",
        ordered_actions(&rpcs)
    );

    gate_query.store(false, Ordering::SeqCst);
    query_release.notify_one();
    wait_update(&update_rx, "Switched(gamma)", |u| {
        matches!(
            u,
            Update::ModelCycled(ModelCycleNotice::Switched { configuration, .. })
                if configuration.model_id == "gamma"
        )
    })
    .await;
    assert_eq!(
        ordered_actions(&rpcs),
        vec![
            ("session.model.update".into(), "beta".into()),
            ("session.submit".into(), "sub-forward".into()),
            ("session.model.update".into(), "gamma".into()),
        ],
        "delayed lookup F2 -> Submit -> F2 must adopt beta, submit, then adopt gamma"
    );

    rpcs.lock().unwrap().clear();
    gate_query.store(true, Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Previous))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("reverse lookup query sent");
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-reverse".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("reverse on beta".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Previous))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate_query.store(false, Ordering::SeqCst);
    query_release.notify_one();
    wait_update(&update_rx, "Switched(alpha)", |u| {
        matches!(
            u,
            Update::ModelCycled(ModelCycleNotice::Switched { configuration, .. })
                if configuration.model_id == "alpha"
        )
    })
    .await;
    assert_eq!(
        ordered_actions(&rpcs),
        vec![
            ("session.model.update".into(), "beta".into()),
            ("session.submit".into(), "sub-reverse".into()),
            ("session.model.update".into(), "alpha".into()),
        ],
        "delayed lookup Shift+F2 -> Submit -> Shift+F2 must adopt beta, submit, then adopt alpha"
    );

    rpcs.lock().unwrap().clear();
    gate_adopt.store(true, Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), adopt_seen.notified())
        .await
        .expect("adopt(beta) sent");
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-during-adopt".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("after adopt beta".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        ordered_actions(&rpcs),
        vec![("session.model.update".into(), "beta".into())],
        "while adopt(beta) is in flight, neither submit nor trailing F2 may run"
    );
    gate_adopt.store(false, Ordering::SeqCst);
    adopt_release.notify_one();
    wait_update(&update_rx, "Switched(gamma) after adopt", |u| {
        matches!(
            u,
            Update::ModelCycled(ModelCycleNotice::Switched { configuration, .. })
                if configuration.model_id == "gamma"
        )
    })
    .await;
    assert_eq!(
        ordered_actions(&rpcs),
        vec![
            ("session.model.update".into(), "beta".into()),
            ("session.submit".into(), "sub-during-adopt".into()),
            ("session.model.update".into(), "gamma".into()),
        ],
        "delayed adopt F2 -> Submit -> F2 must finish adopt beta, submit, then adopt gamma"
    );

    rpcs.lock().unwrap().clear();
    disconnect_on_query.store(true, Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("disconnect lookup query sent");
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-disconnect".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("lost on disconnect".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    disconnect_release.notify_one();
    wait_update(&update_rx, "DraftNotSent", |u| {
        matches!(
            u,
            Update::DraftNotSent { parts, message }
                if message == "Reconnecting to App Server"
                    && matches!(parts.as_slice(), [DraftPart::Text(text)] if text == "lost on disconnect")
        )
    })
    .await;
    wait_update(&update_rx, "Reconnected", |u| {
        matches!(u, Update::Reconnected { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        ordered_actions(&rpcs).is_empty(),
        "neither submit nor trailing F2 may replay after reconnect: {:?}",
        ordered_actions(&rpcs)
    );
    let query_count = rpcs
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "provider.models.query")
        .count();
    assert_eq!(
        query_count, 1,
        "trailing F2 must be discarded on disconnect instead of issuing a new query after reconnect"
    );

    drop(cmd_tx);
    let _ = tokio::task::spawn_blocking(move || runner.join()).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
}

#[cfg(unix)]
#[tokio::test]
async fn model_cycling_coalesces_per_submit_segment_and_cancel_drops_trailing_cycles() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options = Options::parse(
        [
            "--home".into(),
            home.path().to_str().unwrap().to_owned(),
            "--resume".into(),
            "s-live".into(),
        ]
        .into_iter(),
    )
    .unwrap();
    options.set_workspace_path(home.path().to_str().unwrap().to_owned());

    let rpcs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded_rpcs = std::sync::Arc::clone(&rpcs);
    let gate_query = std::sync::Arc::new(AtomicBool::new(false));
    let gate_query_server = std::sync::Arc::clone(&gate_query);
    let query_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let query_seen_server = std::sync::Arc::clone(&query_seen);
    let query_release = std::sync::Arc::new(tokio::sync::Notify::new());
    let query_release_server = std::sync::Arc::clone(&query_release);
    let submit_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let submit_seen_server = std::sync::Arc::clone(&submit_seen);

    let server = tokio::spawn(async move {
        let caps = serde_json::to_value(dim_agent_types::CatalogCapabilities::with_limits(
            128_000, 16_384,
        ))
        .unwrap();
        let row = |model_id: &str| {
            json!({
                "providerId": "p1",
                "providerName": "p1",
                "version": 1,
                "disabled": false,
                "preferences": {},
                "model": {
                    "id": model_id,
                    "name": model_id,
                    "unavailableReason": null,
                    "capabilities": caps.clone(),
                    "metadata": null,
                }
            })
        };
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, writer) = stream.into_split();
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(writer));
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                break;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            if method == "provider.models.query" {
                recorded_rpcs
                    .lock()
                    .unwrap()
                    .push((method.clone(), String::new()));
                query_seen_server.notify_one();
                let id = request["id"].clone();
                let reply = json!({"jsonrpc":"2.0","id":id,"result":{
                    "models": [row("alpha"), row("beta"), row("gamma"), row("delta")],
                    "next": null,
                    "empty": [],
                }});
                if gate_query_server.load(Ordering::SeqCst) {
                    let writer_clone = std::sync::Arc::clone(&writer);
                    let release = std::sync::Arc::clone(&query_release_server);
                    tokio::spawn(async move {
                        release.notified().await;
                        let mut guard = writer_clone.lock().await;
                        let _ = guard.write_all(format!("{reply}\n").as_bytes()).await;
                    });
                } else {
                    let mut guard = writer.lock().await;
                    if guard
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                continue;
            }
            let reply = match method.as_str() {
                "hello" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "instanceId":"coalesce-cancel-test","serverVersion":"test","protocolVersion":4,
                    "features":[
                        "session.create",
                        "session.attach",
                        "session.branches",
                        "session.methods",
                        "session.history",
                        "session.history.latestTurn",
                        "session.input.pending.blockPresence",
                        "session.model.get",
                        "provider.models.query"
                    ],
                    "daemonProfile":{"kind":"product"}
                }}),
                "session.attach" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "sequence":1,
                    "model":{"providerId":"p1","modelId":"alpha"},
                    "cwd":"/tmp"
                }}),
                "session.methods" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "methods":[
                        {"name":"session.input.pending","mutating":false},
                        {"name":"session.turn.get","mutating":false}
                    ]
                }}),
                "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "defaultBranchId":"main",
                    "branches":[{"branchId":"main","state":"open","head":1}]
                }}),
                "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "events":[],"through":1,"nextAfter":1,"done":true
                }}),
                "session.input.pending" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "branchId":"main","through":1,"inputs":[],"next":null
                }}),
                "session.turn.get" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "branchId":"main","through":1,"turn":null,"output":null
                }}),
                "session.model.update" => {
                    let model_id = request["params"]["modelId"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    recorded_rpcs
                        .lock()
                        .unwrap()
                        .push((method.clone(), model_id.clone()));
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "outcome":"adopted",
                        "model":{
                            "providerId": request["params"]["providerId"],
                            "modelId": model_id,
                        }
                    }})
                }
                "session.submit" => {
                    let submission_id = request["params"]["submissionId"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    recorded_rpcs
                        .lock()
                        .unwrap()
                        .push((method.clone(), submission_id));
                    submit_seen_server.notify_one();
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{"event":{}}})
                }
                "account.providers" => json!({"jsonrpc":"2.0","id":request["id"],"result":[]}),
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
            };
            let mut guard = writer.lock().await;
            if guard
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (update_tx, update_rx) = mpsc::channel();
    let runner = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let ctx = rutis::Ctx::root().unwrap();
                run(options, client, None, cmd_rx, update_tx, ctx).await;
            });
    });

    async fn wait_update(
        update_rx: &mpsc::Receiver<Update>,
        label: &str,
        predicate: impl Fn(&Update) -> bool,
    ) -> Update {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match update_rx.try_recv() {
                Ok(update) if predicate(&update) => return update,
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for {label}"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("update channel closed before {label}");
                }
            }
        }
    }

    let ordered_actions = |rpcs: &std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>| {
        rpcs.lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "session.model.update" || m == "session.submit")
            .cloned()
            .collect::<Vec<_>>()
    };

    wait_update(
        &update_rx,
        "Ready(alpha)",
        |u| matches!(u, Update::Ready(config) if config.model_id == "alpha"),
    )
    .await;

    rpcs.lock().unwrap().clear();
    gate_query.store(true, Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("coalesced lookup query sent");
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-gamma".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("on gamma".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    gate_query.store(false, Ordering::SeqCst);
    query_release.notify_one();
    wait_update(&update_rx, "Switched(alpha)", |u| {
        matches!(
            u,
            Update::ModelCycled(ModelCycleNotice::Switched { configuration, .. })
                if configuration.model_id == "alpha"
        )
    })
    .await;
    assert_eq!(
        ordered_actions(&rpcs),
        vec![
            ("session.model.update".into(), "gamma".into()),
            ("session.submit".into(), "sub-gamma".into()),
            ("session.model.update".into(), "alpha".into()),
        ],
        "consecutive cycles before and after a submit must coalesce within their own segment"
    );

    rpcs.lock().unwrap().clear();
    gate_query.store(true, Ordering::SeqCst);
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), query_seen.notified())
        .await
        .expect("cancelled lookup query sent");
    cmd_tx
        .send(Command::SubmitDraft {
            submission_id: "sub-after-select".into(),
            session: Origin::Session("s-live".into()),
            line: "main".into(),
            parts: vec![DraftPart::Text("on delta".into())],
            mode: crate::model::session::SubmitMode::Queue,
            preparation: None,
        })
        .unwrap();
    cmd_tx
        .send(Command::CycleModel(ModelCycleDirection::Next))
        .unwrap();
    cmd_tx
        .send(Command::SelectModel {
            provider_id: "p1".into(),
            model_id: "delta".into(),
            reasoning_effort: None,
            label: "delta".into(),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), submit_seen.notified())
        .await
        .expect("deferred submit runs after explicit SelectModel");
    gate_query.store(false, Ordering::SeqCst);
    query_release.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        ordered_actions(&rpcs),
        vec![
            ("session.model.update".into(), "delta".into()),
            ("session.submit".into(), "sub-after-select".into()),
        ],
        "cancelling a model cycle via SelectModel must drop trailing queued CycleModel commands"
    );

    drop(cmd_tx);
    let _ = tokio::task::spawn_blocking(move || runner.join()).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
}

#[cfg(unix)]
#[tokio::test]
async fn worker_resolves_caches_and_refreshes_provider_display_names() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const UUID_A: &str = "018ec73f-0000-7000-8000-000000000001";
    const UUID_B: &str = "018ec73f-0000-7000-8000-000000000002";
    const UUID_MISSING: &str = "018ec73f-0000-7000-8000-000000000099";

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    options.resolve_workspace().unwrap();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);
    let name_a = std::sync::Arc::new(std::sync::Mutex::new("Volcengine Ark".to_owned()));
    let server_name_a = std::sync::Arc::clone(&name_a);

    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                return;
            };
            let method = request["method"].as_str().unwrap_or("").to_owned();
            recorded.lock().unwrap().push(request.clone());
            let reply = match method.as_str() {
                "hello" => {
                    let mut features = TEST_FEATURES.to_vec();
                    features.extend([
                        "session.model.preview",
                        "session.attach",
                        "session.branches",
                        "provider.management",
                        "provider.management.list",
                        "provider.create",
                        "provider.update",
                        "provider.probe",
                    ]);
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "instanceId":"provider-names","serverVersion":"test","protocolVersion":4,
                        "features":features,"daemonProfile":{"kind":"product"}
                    }})
                }
                "session.model.preview" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "model":{"providerId":UUID_A,"modelId":"deepseek-v4-1-flash-261214"},
                    "modelPreferences":{"reasoningEffort":"high"}
                }}),
                "session.attach" => {
                    let provider_id = match request["params"]["sessionId"].as_str() {
                        Some("s-a") => UUID_A,
                        Some("s-b") => UUID_B,
                        _ => UUID_MISSING,
                    };
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "sequence":1,"cwd":"/tmp","model":{"providerId":provider_id,"modelId":"m1"}
                    }})
                }
                "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "defaultBranchId":"main",
                    "branches":[{"branchId":"main","state":"open","head":1}]
                }}),
                "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "events":[],"through":1,"nextAfter":1,"done":true
                }}),
                "provider.management.list" => {
                    let current_a = server_name_a.lock().unwrap().clone();
                    match request["params"].get("providerId").and_then(|v| v.as_str()) {
                        Some(UUID_A) => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "drivers":[],"errors":[],"next":null,
                            "providers":[{
                                "providerId":UUID_A,"displayName":current_a,"source":"custom",
                                "credentialAuthority":"static","version":2,"enabled":true,"actions":[],
                                "connection":{"driverKind":"openai-compatible","auth":{"type":"bearer"},"baseUrl":"https://ark.example/v1","credentialConfigured":true,"headerNames":[],"proxyUrl":null,"proxyAuthConfigured":false,"timeoutMs":null}
                            }]
                        }}),
                        Some(UUID_B) => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "drivers":[],"errors":[],"next":null,
                            "providers":[{
                                "providerId":UUID_B,"displayName":"SiliconFlow","source":"custom",
                                "credentialAuthority":"static","version":1,"enabled":true,"actions":[],
                                "connection":{"driverKind":"openai-compatible","auth":{"type":"bearer"},"baseUrl":"https://sf.example/v1","credentialConfigured":true,"headerNames":[],"proxyUrl":null,"proxyAuthConfigured":false,"timeoutMs":null}
                            }]
                        }}),
                        Some(UUID_MISSING) => json!({"jsonrpc":"2.0","id":request["id"],"error":{
                            "code":-32000,"message":"Provider not found","data":{"code":"provider_not_found"}
                        }}),
                        None => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "drivers":[],"errors":[],"next":null,
                            "providers":[{
                                "providerId":UUID_A,"displayName":current_a,"source":"custom",
                                "credentialAuthority":"static","version":3,"enabled":true,"actions":[],
                                "connection":{"driverKind":"openai-compatible","auth":{"type":"bearer"},"baseUrl":"https://ark.example/v1","credentialConfigured":true,"headerNames":[],"proxyUrl":null,"proxyAuthConfigured":false,"timeoutMs":null}
                            }]
                        }}),
                        _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "drivers":[],"errors":[],"next":null,"providers":[]
                        }}),
                    }
                }
                "provider.update" => {
                    let current_a = server_name_a.lock().unwrap().clone();
                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "providerId":UUID_A,"displayName":current_a,"source":"custom",
                        "credentialAuthority":"static","version":3,"enabled":true,"actions":[],
                        "connection":{"driverKind":"openai-compatible","auth":{"type":"bearer"},"baseUrl":"https://ark.example/v1","credentialConfigured":true,"headerNames":[],"proxyUrl":null,"proxyAuthConfigured":false,"timeoutMs":null},
                        "modelsListed":"listed"
                    }})
                }
                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{"ok":true}}),
            };
            if writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });

    let client = Client::connect(&dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    })
    .await
    .unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());

    worker
        .preview_model(Instant::now() + Duration::from_secs(5))
        .await
        .unwrap();
    while !worker.opening_reads.is_empty() {
        let message = worker.client.next().await.unwrap();
        worker.message(message).await.unwrap();
    }
    let resolved: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resolved,
        vec![(UUID_A.into(), Some("Volcengine Ark".into()))]
    );

    sent.lock().unwrap().clear();
    worker
        .attach("s-a".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "provider.management.list"),
        "cached provider name should not re-query on attach"
    );
    let cached_a: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        cached_a,
        vec![(UUID_A.into(), Some("Volcengine Ark".into()))],
        "attach should push cached provider name to TUI without re-querying"
    );

    worker
        .attach("s-b".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    while !worker.opening_reads.is_empty() {
        let message = worker.client.next().await.unwrap();
        worker.message(message).await.unwrap();
    }
    let resolved_b: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resolved_b,
        vec![(UUID_B.into(), Some("SiliconFlow".into()))]
    );

    *name_a.lock().unwrap() = "Ark Renamed".into();
    worker
        .command(Command::Provider(ProviderAction::Configure {
            provider_id: UUID_A.into(),
            expected_version: 2,
            api_key: None,
            base_url: None,
            enabled: Some(true),
            glued_prefix: None,
        }))
        .await
        .unwrap();
    let updated_names: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        updated_names,
        vec![(UUID_A.into(), Some("Ark Renamed".into()))]
    );

    sent.lock().unwrap().clear();
    worker
        .attach("s-missing".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    while !worker.opening_reads.is_empty() {
        let message = worker.client.next().await.unwrap();
        worker.message(message).await.unwrap();
    }
    let missing_updates: Vec<_> = receiver.try_iter().collect();
    assert!(
        !missing_updates
            .iter()
            .any(|u| matches!(u, Update::Notice(_) | Update::ProviderName { .. })),
        "unresolved provider should fall back silently"
    );
    sent.lock().unwrap().clear();
    worker.poll_provider_name().await;
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "provider.management.list"),
        "unresolved provider lookup should not retry in a tight loop"
    );

    drop(worker);
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn worker_invalidates_provider_names_on_reconnect_and_ignores_stale_opening_replies() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const UUID_A: &str = "018ec73f-0000-7000-8000-000000000011";
    const UUID_B: &str = "018ec73f-0000-7000-8000-000000000012";

    let home = tempfile::tempdir().unwrap();
    let endpoint = home.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut options =
        Options::parse(["--home".into(), home.path().to_str().unwrap().to_owned()].into_iter())
            .unwrap();
    options.resolve_workspace().unwrap();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = std::sync::Arc::clone(&sent);

    let server = tokio::spawn(async move {
        let features = || {
            let mut list = TEST_FEATURES.to_vec();
            list.extend([
                "session.attach",
                "session.branches",
                "provider.management",
                "provider.management.list",
                "provider.create",
                "provider.update",
                "provider.probe",
            ]);
            list
        };
        let provider_entry = |id: &str, name: &str, version: u32| {
            json!({
                "providerId":id,"displayName":name,"source":"custom",
                "credentialAuthority":"static","version":version,"enabled":true,"actions":[],
                "connection":{"driverKind":"openai-compatible","auth":{"type":"bearer"},"baseUrl":"https://ark.example/v1","credentialConfigured":true,"headerNames":[],"proxyUrl":null,"proxyAuthConfigured":false,"timeoutMs":null}
            })
        };

        let mut tasks = Vec::new();
        for generation in 1..=2 {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let recorded = std::sync::Arc::clone(&recorded);
            tasks.push(tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                let mut held_b_lookup: Option<serde_json::Value> = None;
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                        break;
                    };
                    let method = request["method"].as_str().unwrap_or("").to_owned();
                    recorded.lock().unwrap().push(request.clone());
                    let reply = match method.as_str() {
                        "hello" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "instanceId":format!("provider-names-{generation}"),"serverVersion":"test","protocolVersion":4,
                            "features":features(),"daemonProfile":{"kind":"product"}
                        }}),
                        "session.attach" => {
                            let provider_id = match request["params"]["sessionId"].as_str() {
                                Some("s-b") => UUID_B,
                                _ => UUID_A,
                            };
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                "sequence":1,"cwd":"/tmp","model":{"providerId":provider_id,"modelId":"m1"}
                            }})
                        }
                        "session.branches" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "defaultBranchId":"main",
                            "branches":[{"branchId":"main","state":"open","head":1}]
                        }}),
                        "session.history" => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "events":[],"through":1,"nextAfter":1,"done":true
                        }}),
                        "provider.management.list" => {
                            match request["params"].get("providerId").and_then(|v| v.as_str()) {
                                Some(UUID_A) if generation == 1 => {
                                    json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                        "drivers":[],"errors":[],"next":null,
                                        "providers":[provider_entry(UUID_A, "  Volcengine\nArk\x1b[31m  ", 2)]
                                    }})
                                }
                                Some(UUID_A) => json!({"jsonrpc":"2.0","id":request["id"],"error":{
                                    "code":-32000,"message":"Provider not found","data":{"code":"provider_not_found"}
                                }}),
                                Some(UUID_B) => {
                                    held_b_lookup = Some(request["id"].clone());
                                    continue;
                                }
                                _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{
                                    "drivers":[],"errors":[],"next":null,
                                    "providers":[provider_entry(UUID_B, "SiliconFlow Renamed", 3)]
                                }}),
                            }
                        }
                        "provider.update" => {
                            if let Some(delayed_id) = held_b_lookup.take() {
                                let stale = json!({"jsonrpc":"2.0","id":delayed_id,"result":{
                                    "drivers":[],"errors":[],"next":null,
                                    "providers":[provider_entry(UUID_B, "Stale Opening Name", 1)]
                                }});
                                if writer
                                    .write_all(format!("{stale}\n").as_bytes())
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            let mut updated = provider_entry(UUID_B, "SiliconFlow Renamed", 3);
                            updated["modelsListed"] = json!("listed");
                            json!({"jsonrpc":"2.0","id":request["id"],"result":updated})
                        }
                        _ => json!({"jsonrpc":"2.0","id":request["id"],"result":{"ok":true}}),
                    };
                    if writer
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    });

    let config = dim_client::ConnectionConfig {
        endpoint,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "dim-cli-test",
        protocol_version: 4,
    };
    let client = Client::connect(&config).await.unwrap();
    let (updates, receiver) = mpsc::channel();
    let mut worker = Worker::new(options, client, updates, rutis::Ctx::root().unwrap());

    worker
        .attach("s-a".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    while !worker.opening_reads.is_empty() {
        let message = worker.client.next().await.unwrap();
        worker.message(message).await.unwrap();
    }
    let initial: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        initial,
        vec![(UUID_A.into(), Some("Volcengine Ark".into()))]
    );

    let old_instance = worker.client.instance_id().to_owned();
    worker.client = Client::connect(&config).await.unwrap();
    sent.lock().unwrap().clear();
    worker
        .restore_after_reconnect(&old_instance, "main", false, false)
        .await
        .unwrap();
    while !worker.opening_reads.is_empty() {
        let message = worker.client.next().await.unwrap();
        worker.message(message).await.unwrap();
    }
    let after_reconnect: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        after_reconnect,
        vec![(UUID_A.into(), None)],
        "reconnect must explicitly invalidate previously resolved provider name when missing"
    );

    sent.lock().unwrap().clear();
    worker.poll_provider_name().await;
    assert!(
        !sent
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["method"] == "provider.management.list"),
        "missing provider after reconnect must not retry in a tight loop"
    );

    worker
        .attach("s-b".into(), SwitchKind::Resumed, false)
        .await
        .unwrap();
    assert!(
        worker.opening_reads.iter().any(|(_, read)| matches!(
            read,
            OpeningRead::ProviderName(provider_id) if provider_id == UUID_B
        )),
        "opening lookup for UUID_B must still be in flight before provider.update"
    );
    let _ = receiver.try_iter().count();

    worker
        .command(Command::Provider(ProviderAction::Configure {
            provider_id: UUID_B.into(),
            expected_version: 2,
            api_key: None,
            base_url: None,
            enabled: Some(true),
            glued_prefix: None,
        }))
        .await
        .unwrap();
    while let Some(buffered) = worker.client.next_buffered() {
        worker.message(buffered).await.unwrap();
    }
    assert!(
        worker.opening_reads.is_empty(),
        "delayed buffered opening reply must be drained and ignored"
    );
    let race_updates: Vec<_> = receiver
        .try_iter()
        .filter_map(|u| match u {
            Update::ProviderName {
                provider_id,
                display_name,
            } => Some((provider_id, display_name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        race_updates,
        vec![(UUID_B.into(), Some("SiliconFlow Renamed".into()))],
        "delayed opening reply must not overwrite newer provider name"
    );
    assert_eq!(
        worker
            .provider_names
            .get(UUID_B)
            .and_then(|name| name.as_deref()),
        Some("SiliconFlow Renamed")
    );

    drop(worker);
    server.await.unwrap();
}
