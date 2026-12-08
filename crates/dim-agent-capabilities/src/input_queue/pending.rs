use super::*;
use dim_agent_runtime::{
    QueryComparison, QueryCursor, QueryFilter, QueryOperand, QueryOutput, QueryPage, QuerySelect,
    QuerySpec, QueryValue, TimelineQuery, TimelineQueryScope,
};
use serde_json::{Value, json};
use std::num::NonZeroU64;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Params {
    #[serde(rename = "sessionId")]
    _session_id: String,
    branch_id: String,
    through: Option<u64>,
    after: Option<QueryCursor>,
    #[serde(default)]
    include_block_presence: bool,
    #[serde(default)]
    include_edit_metadata: bool,
}

fn event_pair_query(branch: &str, sequence: u64) -> TimelineQuery {
    TimelineQuery {
        scope: TimelineQueryScope::Branch,
        from: Some(TimelinePosition {
            branch_id: branch.into(),
            sequence: sequence.saturating_sub(1).max(1),
        }),
        through: Some(sequence),
        include_publishing: false,
        query: QuerySpec {
            filter: None,
            select: QuerySelect::Events,
            group_by: vec![],
            pick: None,
            order_by: vec![dim_agent_runtime::QueryOrder {
                key: dim_agent_runtime::QueryOrderKey::Position,
                direction: dim_agent_runtime::TimelineQueryDirection::Descending,
            }],
        },
        page: Some(QueryPage {
            limit: NonZeroU64::new(2).unwrap(),
            after: None,
        }),
    }
}

pub(super) async fn original_input(
    tree: &TimelineTree,
    branch: &str,
    id: &str,
    sequence: u64,
) -> std::result::Result<InputMessageData, RpcError> {
    let invalid = || RpcError::invalid("steerSequence must identify the specified operator input");
    if sequence == 0 || sequence > tree.dispatched_head(branch)? {
        return Err(invalid());
    }
    let result = tree
        .read(branch.into(), event_pair_query(branch, sequence))
        .await?;
    let QueryOutput::Events { events } = result.result else {
        unreachable!("original input selection")
    };
    let input = events
        .first()
        .map(|row| row.event.as_ref())
        .filter(|event| event.id == id && event.sequence == sequence)
        .ok_or_else(invalid)?;
    let EventKind::InputMessage(data) = &input.kind else {
        return Err(invalid());
    };
    let mut data = data.clone();
    if let Some(refs) =
        ReferencedAttachments::preceding(input, events.get(1).map(|row| row.event.as_ref()))
            .map_err(|error| AgentError::Storage(error.to_string()))?
    {
        data.restore_attachment_refs(refs.attachments)
            .map_err(|error| AgentError::Storage(error.into()))?;
    }
    if data.user.is_none() {
        return Err(invalid());
    }
    let head = tree.dispatched_head(branch)?;
    let latest_update = tree
        .read(
            branch.into(),
            TimelineQuery {
                scope: TimelineQueryScope::Branch,
                from: None,
                through: Some(head),
                include_publishing: false,
                query: QuerySpec {
                    filter: Some(QueryFilter::And {
                        conditions: vec![
                            QueryFilter::In {
                                value: QueryOperand::Field {
                                    path: "kind".into(),
                                },
                                values: vec![json!("input/updated")],
                            },
                            QueryFilter::In {
                                value: QueryOperand::Field {
                                    path: "data.input_id".into(),
                                },
                                values: vec![json!(id)],
                            },
                        ],
                    }),
                    select: QuerySelect::Events,
                    group_by: vec![],
                    pick: Some(dim_agent_runtime::QueryPick::Last),
                    order_by: vec![],
                },
                page: Some(QueryPage {
                    limit: NonZeroU64::MIN,
                    after: None,
                }),
            },
        )
        .await?;
    let QueryOutput::Events { events: updated } = latest_update.result else {
        unreachable!("updated input selection")
    };
    if let Some(updated_row) = updated.first()
        && let EventKind::InputUpdated(updated_data) = &updated_row.event.kind
    {
        let mut user = updated_data.user.clone();
        if updated_row.event.sequence > 1 {
            let prev_reply = tree
                .read(
                    branch.into(),
                    event_pair_query(branch, updated_row.event.sequence),
                )
                .await?;
            let QueryOutput::Events {
                events: prev_events,
            } = prev_reply.result
            else {
                unreachable!("preceding attachment selection")
            };
            if let Some(refs) = ReferencedAttachments::preceding(
                updated_row.event.as_ref(),
                prev_events.get(1).map(|row| row.event.as_ref()),
            )
            .map_err(|error| AgentError::Storage(error.to_string()))?
            {
                restore_user_attachment_refs(&mut user, refs.attachments)
                    .map_err(|error| AgentError::Storage(error.into()))?;
            }
        }
        data.user = Some(user);
    }
    Ok(data)
}

pub(super) async fn read(
    tree: &TimelineTree,
    value: Value,
    cancel: &CancellationToken,
) -> std::result::Result<Value, RpcError> {
    let p: Params = params(value)?;
    let mut query = TimelineQuery {
        scope: TimelineQueryScope::Branch,
        from: None,
        through: p.through,
        include_publishing: false,
        query: QuerySpec {
            filter: Some(QueryFilter::And {
                conditions: vec![
                    QueryFilter::In {
                        value: QueryOperand::Field {
                            path: "kind".into(),
                        },
                        values: vec![json!("input/message")],
                    },
                    QueryFilter::Not {
                        condition: Box::new(QueryFilter::Present {
                            value: QueryOperand::Field {
                                path: "data.handover".into(),
                            },
                        }),
                    },
                    QueryFilter::Not {
                        condition: Box::new(QueryFilter::Exists {
                            condition: Box::new(QueryFilter::And {
                                conditions: vec![
                                    QueryFilter::In {
                                        value: QueryOperand::Field {
                                            path: "kind".into(),
                                        },
                                        values: vec![
                                            json!("input/consumed"),
                                            json!("input/deleted"),
                                        ],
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
            select: QuerySelect::Fields {
                fields: [
                    "id",
                    "position.sequence",
                    "data.mode",
                    "data.user",
                    "data.blocks[0].type",
                    "data.submission_id",
                ]
                .map(String::from)
                .to_vec(),
            },
            group_by: vec![],
            pick: None,
            order_by: vec![],
        },
        page: Some(QueryPage {
            limit: NonZeroU64::new(128).unwrap(),
            after: p.after,
        }),
    };
    let selected = tokio::select! {
        _ = cancel.cancelled() => return Err(RpcError::interrupted()),
        result = tree.read(p.branch_id.clone(), query.clone()) => result?,
    };
    let QueryOutput::Rows { rows } = selected.result else {
        unreachable!("input fields")
    };
    let mut inputs = Vec::with_capacity(rows.len());
    for row in rows {
        let [
            QueryValue::Value { value: id },
            QueryValue::Value { value: sequence },
            mode,
            user,
            first_block_type,
            submission_id,
        ] = row.values.as_slice()
        else {
            unreachable!("input identity")
        };
        let user = match user {
            QueryValue::Value { value } if !value.is_null() => {
                Some(serde_json::from_value::<UserInput>(value.clone()).expect("stored user input"))
            }
            _ => None,
        };
        let mode = match mode {
            QueryValue::Value { value } if !value.is_null() => {
                serde_json::from_value(value.clone()).expect("stored input mode")
            }
            _ if user.is_some() => InputMode::Queue,
            _ => InputMode::Append,
        };
        let submission_id = if p.include_edit_metadata {
            match submission_id {
                QueryValue::Value { value } => value.as_str().map(str::to_owned),
                _ => None,
            }
        } else {
            None
        };
        inputs.push(PendingInput {
            input_id: id.as_str().expect("input id").into(),
            sequence: sequence.as_u64().expect("input sequence"),
            mode,
            user,
            applied: false,
            has_raw_blocks: p
                .include_block_presence
                .then_some(matches!(first_block_type, QueryValue::Value { .. })),
            revision: p.include_edit_metadata.then_some(0),
            submission_id,
        });
    }
    if !inputs.is_empty() {
        let input_ids: Vec<Value> = inputs.iter().map(|input| json!(input.input_id)).collect();
        query.through = Some(selected.through);
        query.query.filter = Some(QueryFilter::And {
            conditions: vec![
                QueryFilter::In {
                    value: QueryOperand::Field {
                        path: "kind".into(),
                    },
                    values: vec![json!("input/applied")],
                },
                QueryFilter::In {
                    value: QueryOperand::Field {
                        path: "data.input_id".into(),
                    },
                    values: input_ids.clone(),
                },
            ],
        });
        query.query.select = QuerySelect::Fields {
            fields: vec!["data.input_id".into()],
        };
        query.page.as_mut().unwrap().after = None;
        loop {
            let applied = tokio::select! {
                _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                result = tree.read(p.branch_id.clone(), query.clone()) => result?,
            };
            let QueryOutput::Rows { rows } = applied.result else {
                unreachable!("applied input identities")
            };
            for row in rows {
                let [QueryValue::Value { value }] = row.values.as_slice() else {
                    unreachable!("applied input identity")
                };
                if let Some(input) = inputs.iter_mut().find(|input| value == &input.input_id) {
                    input.applied = true;
                }
            }
            let Some(next) = applied.next else {
                break;
            };
            query.page.as_mut().unwrap().after = Some(next);
        }

        let mut updates = TimelineQuery {
            scope: TimelineQueryScope::Branch,
            from: None,
            through: Some(selected.through),
            include_publishing: false,
            query: QuerySpec {
                filter: Some(QueryFilter::And {
                    conditions: vec![
                        QueryFilter::In {
                            value: QueryOperand::Field {
                                path: "kind".into(),
                            },
                            values: vec![json!("input/updated")],
                        },
                        QueryFilter::In {
                            value: QueryOperand::Field {
                                path: "data.input_id".into(),
                            },
                            values: input_ids,
                        },
                    ],
                }),
                select: QuerySelect::Fields {
                    fields: vec![
                        "data.input_id".into(),
                        "data.user".into(),
                        "data.revision".into(),
                    ],
                },
                group_by: vec!["data.input_id".into()],
                pick: Some(dim_agent_runtime::QueryPick::Last),
                order_by: vec![],
            },
            page: Some(QueryPage {
                limit: NonZeroU64::new(128).unwrap(),
                after: None,
            }),
        };
        loop {
            let reply = tokio::select! {
                _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                result = tree.read(p.branch_id.clone(), updates.clone()) => result?,
            };
            let QueryOutput::Rows { rows } = reply.result else {
                unreachable!("updated pending inputs")
            };
            for row in rows {
                let [
                    QueryValue::Value { value: id },
                    QueryValue::Value { value: user },
                    QueryValue::Value { value: revision },
                ] = row.values.as_slice()
                else {
                    unreachable!("updated pending input fields")
                };
                if let Some(input) = inputs.iter_mut().find(|input| id == &input.input_id) {
                    input.user = Some(
                        serde_json::from_value::<UserInput>(user.clone())
                            .expect("stored updated user input"),
                    );
                    if p.include_edit_metadata {
                        input.revision = revision.as_u64();
                    }
                }
            }
            let Some(next) = reply.next else {
                break;
            };
            updates.page.as_mut().unwrap().after = Some(next);
        }
    }
    Ok(
        json!({"branchId":p.branch_id,"through":selected.through,"inputs":inputs,"next":selected.next}),
    )
}
