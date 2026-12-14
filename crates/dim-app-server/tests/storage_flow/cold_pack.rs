use super::*;
use dim_agent_runtime::{
    MemoryTimelineStore, QueryComparison, QueryFilter, QueryOperand, QueryOrder, QueryOrderKey,
    QueryOutput, QueryPage, QuerySelect, QuerySpec, TimelineQueryDirection, TimelineReadScope,
    TimelineReadSegment,
};
use dim_agent_types::RecoverySnapshot;
use dim_app_server::storage::{backup_store, export_timeline, restore_store, seal_store};
use serde_json::json;
use std::num::NonZeroU64;

fn big_tool(name: &str, seed: usize) -> ToolDefinition {
    serde_json::from_value(json!({
        "name": name,
        "description": format!("tool-{seed} {}", "schema description repeated text ".repeat(120)),
        "inputSchema": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "cwd": {"type": "string"}
            }
        },
        "source": "static"
    }))
    .unwrap()
}

fn big_snapshot() -> ModelCapabilitySnapshot {
    let mut capabilities = ModelCapabilities::with_limits(258_000, 128_000);
    capabilities.provider_state = Some(
        json!({"capabilities_blob": "capability-metadata-".repeat(160)})
            .as_object()
            .unwrap()
            .clone(),
    );
    ModelCapabilitySnapshot {
        target: ModelId {
            provider_id: "mock-provider".into(),
            model_id: "mock-model".into(),
        },
        capabilities,
        reasoning: None,
        service_tier: None,
    }
}

fn build_rich_session_events(session_idx: usize, steps: usize) -> Vec<StoredEvent> {
    let mut events = Vec::new();
    let mut messages = Vec::new();
    let tools = Arc::new(vec![big_tool("exec", 0), big_tool("read_file", 1)]);
    let system = Arc::new(SystemPrompt::Text(format!(
        "System prompt header. {}",
        "Follow engineering constraints strictly. ".repeat(220)
    )));
    let cap_snap = big_snapshot();
    let mut seq = 0u64;
    let mut push =
        |id: String, kind: EventKind, batch_end_delta: u64, trace: Option<TimelineTrace>| {
            seq += 1;
            let record = StoredEvent {
                event: Arc::new(AgentEvent {
                    id,
                    sequence: seq,
                    create_at: 1_700_000_000_000 + (session_idx as u64) * 1000 + seq * 17,
                    tags: None,
                    parent_call_id: None,
                    kind,
                }),
                trace,
                batch_end: seq + batch_end_delta,
            };
            events.push(record);
            seq
        };

    for step in 0..steps {
        let turn_id = uuid::Uuid::now_v7().to_string();
        let req_id = uuid::Uuid::now_v7().to_string();
        let input_id = if session_idx == 0 && step == 0 {
            "event-1".to_owned()
        } else {
            uuid::Uuid::now_v7().to_string()
        };
        let prompt_text = if step == 0 {
            format!(
                "User task {session_idx}-{step} needle_alpha_token {{\"$b\":1}} {}",
                "context detail ".repeat(40)
            )
        } else {
            format!("Followup {session_idx}-{step} {}", "detail ".repeat(30))
        };
        let input_seq = push(
            input_id.clone(),
            EventKind::InputMessage(InputMessageData::text(
                prompt_text.clone(),
                Some(InputMode::Queue),
            )),
            0,
            None,
        );
        push(
            uuid::Uuid::now_v7().to_string(),
            EventKind::InputConsumed(InputConsumedData {
                input_id: input_id.clone(),
            }),
            0,
            None,
        );

        messages.push(Message::text(Role::User, &prompt_text));
        let mut req = ModelRequest::new("mock-provider", "mock-model", messages.clone());
        req.tools = Some(tools.clone());
        req.system = Some(system.clone());
        req.capability_snapshot = Some(cap_snap.clone());
        let req = Arc::new(req);

        let prep_kind = EventKind::ContextPrepare(ContextPrepareData {
            turn_id: turn_id.clone(),
            request_id: req_id.clone(),
            through: input_seq,
            request: req.clone(),
            configuration: None,
            prompt: None,
            recovery: None,
            failure_chain: None,
        });
        let prep_id = uuid::Uuid::now_v7().to_string();
        let prep_trace = if step == 0 {
            Some(TimelineTrace {
                event_id: prep_id.clone(),
                original: EventDraft::new(prep_kind.clone()),
                steps: vec![],
            })
        } else {
            None
        };
        push(prep_id, prep_kind, 1, prep_trace);
        push(
            uuid::Uuid::now_v7().to_string(),
            EventKind::ModelCall(ModelCallData {
                turn_id: turn_id.clone(),
                request_id: req_id.clone(),
                request: req,
                configuration: None,
                prompt: None,
                failure_chain: None,
            }),
            0,
            None,
        );

        let mut thinking_full = String::new();
        for d in 0..6 {
            let chunk = format!(
                "thinking-{session_idx}-{step}-{d} {} ",
                "reasoning over repository state ".repeat(14)
            );
            thinking_full.push_str(&chunk);
            push(
                uuid::Uuid::now_v7().to_string(),
                EventKind::Thinking(DeltaData {
                    turn_id: turn_id.clone(),
                    request_id: req_id.clone(),
                    delta: chunk,
                }),
                0,
                None,
            );
        }
        let text_parts = [
            format!("partial reply {session_idx}-{step} cross_del"),
            format!("ta_bridge_needle_{session_idx} finished."),
        ];
        for part in text_parts {
            push(
                uuid::Uuid::now_v7().to_string(),
                EventKind::Text(DeltaData {
                    turn_id: turn_id.clone(),
                    request_id: req_id.clone(),
                    delta: part,
                }),
                0,
                None,
            );
        }

        let call = ToolCall {
            id: format!("call-{session_idx}-{step}"),
            name: "exec".into(),
            input: serde_json::from_value(json!({
                "command": format!("cargo test step_{step} -- {}", "arg_value ".repeat(60)),
                "literal_marker": {"$b": 42, "nested": {"$e": "keep"}}
            }))
            .unwrap(),
        };
        push(
            uuid::Uuid::now_v7().to_string(),
            EventKind::ToolUse(ToolUseData {
                turn_id: turn_id.clone(),
                request_id: req_id.clone(),
                call: call.clone(),
            }),
            0,
            None,
        );
        let call_id = uuid::Uuid::now_v7().to_string();
        push(
            call_id.clone(),
            EventKind::ToolCall(ToolCallData {
                turn_id: turn_id.clone(),
                request_id: req_id.clone(),
                calls: vec![call.clone()],
            }),
            0,
            None,
        );
        let result_text = format!(
            "tool-out-{session_idx}-{step} tool_needle_{session_idx}_{step} {}",
            "stdout line with repeated compilation output\n".repeat(95)
        );
        push(
            uuid::Uuid::now_v7().to_string(),
            EventKind::ToolResult(ToolResultData {
                turn_id: turn_id.clone(),
                request_id: req_id.clone(),
                call_event_id: Some(call_id),
                results: vec![ToolCallResult {
                    call_id: call.id.clone(),
                    result: ToolResult::text(&result_text),
                }],
            }),
            0,
            None,
        );
        messages.push(Message::text(Role::Assistant, &thinking_full));
        messages.push(Message::text(Role::User, &result_text));
    }

    push(
        uuid::Uuid::now_v7().to_string(),
        EventKind::InputMessage(InputMessageData::text(
            "pending unconsumed tail input",
            Some(InputMode::Queue),
        )),
        0,
        None,
    );
    events
}

async fn append_batched(store: &impl TimelineStore, target: TimelineKey, events: Vec<StoredEvent>) {
    let mut iter = events.into_iter();
    while let Some(first) = iter.next() {
        let extra = (first.batch_end - first.event.sequence) as usize;
        let mut batch = vec![first];
        batch.extend(iter.by_ref().take(extra));
        let (tx, rx) = tokio::sync::oneshot::channel();
        store
            .append(
                target.clone(),
                batch,
                Box::new(move |res| {
                    let _ = tx.send(res);
                }),
            )
            .unwrap();
        rx.await.unwrap().unwrap();
    }
}

fn full_scope(session: &str, branch: &str, through: u64) -> TimelineReadScope {
    TimelineReadScope {
        key: key(session, branch),
        through,
        segments: vec![TimelineReadSegment {
            branch_id: branch.into(),
            from: 1,
            through,
            stored_through: through,
            tail: vec![],
        }],
    }
}

async fn assert_query_parity(
    mem: &MemoryTimelineStore,
    sql: &SqliteTimelineStore,
    scope: &TimelineReadScope,
    spec: &QuerySpec,
    page_limit: Option<u64>,
) {
    let mut mem_after = None;
    let mut sql_after = None;
    loop {
        let mem_page = page_limit.map(|l| QueryPage {
            limit: NonZeroU64::new(l).unwrap(),
            after: mem_after.clone(),
        });
        let sql_page = page_limit.map(|l| QueryPage {
            limit: NonZeroU64::new(l).unwrap(),
            after: sql_after.clone(),
        });
        let m = mem.query(scope, spec, mem_page.as_ref()).await.unwrap();
        let s = sql.query(scope, spec, sql_page.as_ref()).await.unwrap();
        assert_eq!(
            serde_json::to_value(&s.result).unwrap(),
            serde_json::to_value(&m.result).unwrap(),
            "query result mismatch for {spec:?}"
        );
        assert_eq!(s.next.is_some(), m.next.is_some(), "next cursor mismatch");
        match (m.next, s.next) {
            (Some(mn), Some(sn)) => {
                mem_after = Some(mn);
                sql_after = Some(sn);
            }
            _ => break,
        }
    }
}

#[tokio::test]
async fn cold_pack_round_trip_and_query_parity_across_all_features() {
    let dir = tempfile::Builder::new()
        .prefix("dim-cold-parity-")
        .tempdir()
        .unwrap();
    let db_path = dir.path().join("dimcode.sqlite");
    let mem = MemoryTimelineStore::default();
    let db = SqliteStorage::open(db_path.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());

    let cfg = SessionConfig::default();
    mem.create_session("s1", &cfg).await.unwrap();
    store.create_session("s1", &cfg).await.unwrap();

    let events = build_rich_session_events(0, 4);
    let head = events.last().unwrap().event.sequence;
    let snap_anchor = events[2].event.clone();
    append_batched(&mem, key("s1", "main"), events.clone()).await;
    append_batched(store.as_ref(), key("s1", "main"), events.clone()).await;

    let snap = RecoverySnapshot {
        sequence: snap_anchor.sequence,
        event_id: snap_anchor.id.clone(),
        interpreter: "dim/context-projection/v4".into(),
        state: r#"{"ok":true}"#.into(),
    };
    mem.save_snapshot(&key("s1", "main"), snap.clone())
        .await
        .unwrap();
    store
        .save_snapshot(&key("s1", "main"), snap.clone())
        .await
        .unwrap();

    let mut before_export = Vec::new();
    export_timeline(db_path.clone(), "s1", &mut before_export)
        .await
        .unwrap();

    store.close().await.unwrap();
    db.close().await.unwrap();

    let sealed = seal_store(db_path.clone(), true).unwrap();
    assert_eq!(sealed.sessions_sealed, 1);

    {
        let conn = Connection::open(&db_path).unwrap();
        for table in [
            "timeline_events",
            "timeline_content",
            "timeline_text",
            "timeline_output_ids",
            "timeline_member_roots",
            "timeline_member_nodes",
            "timeline_snapshots",
        ] {
            let count: i64 = conn
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session_id='s1'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "hot table {table} must be empty after seal");
        }
    }

    let mut after_export = Vec::new();
    export_timeline(db_path.clone(), "s1", &mut after_export)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(after_export).unwrap(),
        String::from_utf8(before_export).unwrap(),
        "export_timeline must be byte-identical before and after cold sealing"
    );

    let db = SqliteStorage::open(db_path.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());

    assert_eq!(store.head(&key("s1", "main")).await.unwrap(), head);
    for seq in 1..=head {
        assert_eq!(
            store.batch_end_at(&key("s1", "main"), seq).await.unwrap(),
            mem.batch_end_at(&key("s1", "main"), seq).await.unwrap(),
            "batch_end_at mismatch at seq {seq}"
        );
    }
    assert_eq!(
        serde_json::to_value(store.trace(&key("s1", "main"), 3).await.unwrap()).unwrap(),
        serde_json::to_value(mem.trace(&key("s1", "main"), 3).await.unwrap()).unwrap()
    );
    assert_eq!(
        store
            .latest_snapshot(&key("s1", "main"), head, "dim/context-projection/v4")
            .await
            .unwrap(),
        Some(snap)
    );

    let scope = full_scope("s1", "main", head);
    let specs: Vec<QuerySpec> = vec![
        QuerySpec {
            filter: None,
            select: QuerySelect::Events,
            group_by: vec![],
            pick: None,
            order_by: vec![QueryOrder {
                key: QueryOrderKey::Position,
                direction: TimelineQueryDirection::Ascending,
            }],
        },
        QuerySpec {
            filter: Some(QueryFilter::Compare {
                left: QueryOperand::Field { path: "id".into() },
                comparison: QueryComparison::Eq,
                right: QueryOperand::Value {
                    value: json!("event-1"),
                },
            }),
            select: QuerySelect::Events,
            group_by: vec![],
            pick: None,
            order_by: vec![],
        },
        QuerySpec {
            filter: Some(QueryFilter::TextCandidate {
                field: "data".into(),
                partition_by: vec![],
                terms: vec!["tool_needle_0_2".into()],
            }),
            select: QuerySelect::Fields {
                fields: vec!["position".into(), "kind".into()],
            },
            group_by: vec![],
            pick: None,
            order_by: vec![],
        },
        QuerySpec {
            filter: Some(QueryFilter::TextCandidate {
                field: "data.delta".into(),
                partition_by: vec!["kind".into(), "data.request_id".into()],
                terms: vec!["cross_delta_bridge_needle_0".into()],
            }),
            select: QuerySelect::Fields {
                fields: vec!["position".into(), "kind".into()],
            },
            group_by: vec![],
            pick: None,
            order_by: vec![],
        },
        QuerySpec {
            filter: Some(QueryFilter::And {
                conditions: vec![
                    QueryFilter::Compare {
                        left: QueryOperand::Field {
                            path: "kind".into(),
                        },
                        comparison: QueryComparison::Eq,
                        right: QueryOperand::Value {
                            value: json!("input/message"),
                        },
                    },
                    QueryFilter::Not {
                        condition: Box::new(QueryFilter::Exists {
                            condition: Box::new(QueryFilter::And {
                                conditions: vec![
                                    QueryFilter::Compare {
                                        left: QueryOperand::Field {
                                            path: "kind".into(),
                                        },
                                        comparison: QueryComparison::Eq,
                                        right: QueryOperand::Value {
                                            value: json!("input/consumed"),
                                        },
                                    },
                                    QueryFilter::Compare {
                                        left: QueryOperand::Field {
                                            path: "data.input_id".into(),
                                        },
                                        comparison: QueryComparison::Eq,
                                        right: QueryOperand::Outer { path: "id".into() },
                                    },
                                ],
                            }),
                        }),
                    },
                ],
            }),
            select: QuerySelect::Events,
            group_by: vec![],
            pick: None,
            order_by: vec![],
        },
    ];

    for spec in &specs {
        assert_query_parity(&mem, &store, &scope, spec, Some(3)).await;
    }

    let mid_scope = full_scope("s1", "main", 1);
    assert_query_parity(&mem, &store, &mid_scope, &specs[4], None).await;

    let miss_spec = QuerySpec {
        filter: Some(QueryFilter::TextCandidate {
            field: "data".into(),
            partition_by: vec![],
            terms: vec!["definitely_nonexistent_trigram_xyz987".into()],
        }),
        select: QuerySelect::Count,
        group_by: vec![],
        pick: None,
        order_by: vec![],
    };
    let miss_res = store.query(&scope, &miss_spec, None).await.unwrap();
    assert_eq!(
        serde_json::to_value(&miss_res.result).unwrap(),
        serde_json::to_value(QueryOutput::Count { count: 0 }).unwrap()
    );
    let miss_exists = store
        .query(
            &scope,
            &QuerySpec {
                select: QuerySelect::Exists,
                ..miss_spec.clone()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&miss_exists.result).unwrap(),
        serde_json::to_value(QueryOutput::Exists { exists: false }).unwrap()
    );

    store.close().await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn cold_pack_resume_hybrid_append_reseal_fork_delete_backup() {
    let dir = tempfile::Builder::new()
        .prefix("dim-cold-lifecycle-")
        .tempdir()
        .unwrap();
    let db_path = dir.path().join("dimcode.sqlite");
    let mem = MemoryTimelineStore::default();
    let db = SqliteStorage::open(db_path.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    mem.create_session("s1", &SessionConfig::default())
        .await
        .unwrap();
    store
        .create_session("s1", &SessionConfig::default())
        .await
        .unwrap();
    let initial = build_rich_session_events(1, 2);
    let sealed_head = initial.last().unwrap().event.sequence;
    let cold_anchor = initial[1].event.clone();
    append_batched(&mem, key("s1", "main"), initial.clone()).await;
    append_batched(store.as_ref(), key("s1", "main"), initial).await;
    store.close().await.unwrap();
    db.close().await.unwrap();

    seal_store(db_path.clone(), true).unwrap();

    let db = SqliteStorage::open(db_path.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    let cold_snap = RecoverySnapshot {
        sequence: cold_anchor.sequence,
        event_id: cold_anchor.id.clone(),
        interpreter: "dim/cold-anchor-test/v1".into(),
        state: r#"{"anchored_on_cold":true}"#.into(),
    };
    store
        .save_snapshot(&key("s1", "main"), cold_snap.clone())
        .await
        .unwrap();
    let loaded_cold_snap = store
        .latest_snapshot(&key("s1", "main"), sealed_head, "dim/cold-anchor-test/v1")
        .await
        .unwrap();
    assert_eq!(loaded_cold_snap, Some(cold_snap));
    let resumed_event = StoredEvent {
        event: Arc::new(AgentEvent {
            id: uuid::Uuid::now_v7().to_string(),
            sequence: sealed_head + 1,
            create_at: 1_700_000_999_000,
            tags: None,
            parent_call_id: None,
            kind: EventKind::InputMessage(InputMessageData::text(
                "resumed_after_seal_token",
                Some(InputMode::Queue),
            )),
        }),
        trace: None,
        batch_end: sealed_head + 1,
    };
    append_batched(&mem, key("s1", "main"), vec![resumed_event.clone()]).await;
    append_batched(store.as_ref(), key("s1", "main"), vec![resumed_event]).await;

    let hybrid_head = sealed_head + 1;
    let scope = full_scope("s1", "main", hybrid_head);
    assert_query_parity(
        &mem,
        &store,
        &scope,
        &QuerySpec {
            filter: None,
            select: QuerySelect::Events,
            group_by: vec![],
            pick: None,
            order_by: vec![QueryOrder {
                key: QueryOrderKey::Position,
                direction: TimelineQueryDirection::Ascending,
            }],
        },
        Some(5),
    )
    .await;

    store
        .fork_session(
            "s1",
            "s1-fork",
            sealed_head,
            &serde_json::to_string(&SessionConfig::default()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        store.head(&key("s1-fork", "main")).await.unwrap(),
        sealed_head + 1
    );

    store.close().await.unwrap();
    db.close().await.unwrap();

    let resealed = seal_store(db_path.clone(), true).unwrap();
    assert!(resealed.sessions_sealed >= 1);

    let db = SqliteStorage::open(db_path.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    store.rollback_session("s1-fork").await.unwrap();
    store.close().await.unwrap();
    db.close().await.unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let p: i64 = conn
        .query_row(
            "SELECT count(*) FROM timeline_cold_packs WHERE session_id = 's1-fork'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let b: i64 = conn
        .query_row(
            "SELECT count(*) FROM timeline_cold_blocks WHERE session_id = 's1-fork'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(p + b, 0);
    drop(conn);

    let archive = dir.path().join("backup-archive");
    let restored_dir = dir.path().join("restored");
    backup_store(db_path.clone(), archive.clone()).unwrap();
    restore_store(archive, restored_dir.clone()).unwrap();
    let mut restored_export = Vec::new();
    export_timeline(
        restored_dir.join("dimcode.sqlite"),
        "s1",
        &mut restored_export,
    )
    .await
    .unwrap();
    assert!(
        String::from_utf8(restored_export)
            .unwrap()
            .contains("resumed_after_seal_token")
    );
}

#[tokio::test]
async fn cold_pack_achieves_large_compression_ratio_on_multi_session_workload() {
    let dir = tempfile::Builder::new()
        .prefix("dim-cold-ratio-")
        .tempdir()
        .unwrap();
    let db_path = dir.path().join("dimcode.sqlite");
    let db = SqliteStorage::open(db_path.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    for idx in 0..12 {
        let sid = format!("bench-{idx}");
        store
            .create_session(&sid, &SessionConfig::default())
            .await
            .unwrap();
        let events = build_rich_session_events(idx, 12);
        append_batched(store.as_ref(), key(&sid, "main"), events).await;
    }
    store.close().await.unwrap();
    db.close().await.unwrap();

    let result = seal_store(db_path.clone(), true).unwrap();
    assert_eq!(result.sessions_sealed, 12);
    let ratio = result.before_bytes as f64 / result.after_bytes.max(1) as f64;
    eprintln!(
        "cold_pack 12x12 benchmark: before={} after={} ratio={ratio:.2}x",
        result.before_bytes, result.after_bytes
    );
    assert!(
        ratio >= 5.0,
        "expected >= 5x size reduction, got {ratio:.2}x ({} -> {})",
        result.before_bytes,
        result.after_bytes
    );
}
