use crate::{
    host::port_faces::InputResultReply,
    methods::{Interruption, MethodDecl, RpcError, SessionMethods, params},
    timeline_tree::{TimelineTree, read::HistorySource},
};
use dim_agent_runtime::*;
use dim_agent_types::{ModelFailureKind, TimelinePosition, TurnEndData, TurnOutcome};
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, Key, TypeKey};
use rutis::{Ctx, Error};
use serde_json::{Value, json};
use std::{num::NonZeroU64, sync::Arc};

fn field_in(path: &str, values: Vec<Value>) -> QueryFilter {
    QueryFilter::In {
        value: QueryOperand::Field { path: path.into() },
        values,
    }
}

fn single_row_query(
    from: Option<TimelinePosition>,
    through: Option<u64>,
    filter: QueryFilter,
    fields: &[&str],
    pick: QueryPick,
) -> TimelineQuery {
    TimelineQuery {
        scope: TimelineQueryScope::Branch,
        from,
        through,
        include_publishing: false,
        query: QuerySpec {
            filter: Some(filter),
            select: QuerySelect::Fields {
                fields: fields.iter().map(|field| (*field).into()).collect(),
            },
            group_by: vec![],
            pick: Some(pick),
            order_by: vec![],
        },
        page: Some(QueryPage {
            limit: NonZeroU64::MIN,
            after: None,
        }),
    }
}

fn input_transition_query(
    from: Option<TimelinePosition>,
    through: Option<u64>,
    input_id: &str,
    fields: &[&str],
) -> TimelineQuery {
    single_row_query(
        from,
        through,
        QueryFilter::And {
            conditions: vec![
                field_in(
                    "kind",
                    vec![json!("input/consumed"), json!("input/deleted")],
                ),
                field_in("data.input_id", vec![json!(input_id)]),
            ],
        },
        fields,
        QueryPick::First,
    )
}

fn turn_start_before_query(through: u64) -> TimelineQuery {
    single_row_query(
        None,
        Some(through),
        field_in("kind", vec![json!("turn/start")]),
        &["data.turn_id"],
        QueryPick::Last,
    )
}

fn expect_rows(output: QueryOutput, context: &str) -> Result<Vec<QueryRow>> {
    match output {
        QueryOutput::Rows { rows } => Ok(rows),
        _ => Err(AgentError::fault(
            "InputResult",
            format!("{context}: expected row output"),
        )),
    }
}

fn row_value<'a>(values: &'a [QueryValue], index: usize, field: &str) -> Result<&'a Value> {
    match values.get(index) {
        Some(QueryValue::Value { value }) => Ok(value),
        _ => Err(AgentError::fault(
            "InputResult",
            format!("missing or absent {field}"),
        )),
    }
}

fn row_u64(values: &[QueryValue], index: usize, field: &str) -> Result<u64> {
    row_value(values, index, field)?
        .as_u64()
        .ok_or_else(|| AgentError::fault("InputResult", format!("invalid u64 for {field}")))
}

fn row_str<'a>(values: &'a [QueryValue], index: usize, field: &str) -> Result<&'a str> {
    row_value(values, index, field)?
        .as_str()
        .ok_or_else(|| AgentError::fault("InputResult", format!("invalid string for {field}")))
}

pub async fn input_result(
    source: HistorySource<'_>,
    branch: &str,
    input_id: &str,
) -> Result<InputResultReply> {
    if input_id.is_empty() {
        return Err(AgentError::InvalidInput("inputId must not be empty".into()));
    }
    let locate = source
        .read(
            branch,
            single_row_query(
                None,
                None,
                QueryFilter::And {
                    conditions: vec![
                        field_in("kind", vec![json!("input/message")]),
                        field_in("id", vec![json!(input_id)]),
                    ],
                },
                &["position.sequence"],
                QueryPick::First,
            ),
        )
        .await?;
    let through = locate.through;
    let rows = expect_rows(locate.result, "input/message")?;
    let Some(row) = rows.first() else {
        return Err(AgentError::InvalidInput(format!(
            "input {input_id} not found on branch {branch}"
        )));
    };
    let mut from_seq = row_u64(&row.values, 0, "input/message position.sequence")?;
    let mut current_id = input_id.to_owned();

    let consumed_seq = loop {
        let reply = source
            .read(
                branch,
                input_transition_query(
                    Some(TimelinePosition {
                        branch_id: branch.to_owned(),
                        sequence: from_seq,
                    }),
                    Some(through),
                    &current_id,
                    &["kind", "position.sequence", "create_at"],
                ),
            )
            .await?;
        let rows = expect_rows(reply.result, "input transition")?;
        let Some(row) = rows.first() else {
            return Ok(InputResultReply::Queued {
                input_id: current_id,
            });
        };
        let kind = row_str(&row.values, 0, "input transition kind")?;
        let seq = row_u64(&row.values, 1, "input transition position.sequence")?;
        if kind == "input/deleted" {
            let mut links = super::input_queue::history_replacements(source, branch, seq).await?;
            if let Some(next_id) = links.remove(&seq) {
                current_id = next_id;
                from_seq = seq;
                continue;
            }
            let at = row_u64(&row.values, 2, "input/deleted create_at")?;
            return Ok(InputResultReply::Withdrawn {
                input_id: current_id,
                at,
            });
        }
        if kind != "input/consumed" {
            return Err(AgentError::fault(
                "InputResult",
                format!("unexpected input transition kind {kind}"),
            ));
        }
        break seq;
    };

    let started = source
        .read(branch, turn_start_before_query(consumed_seq))
        .await?;
    let rows = expect_rows(started.result, "turn/start")?;
    let Some(row) = rows.first() else {
        return Err(AgentError::InvalidInput(format!(
            "input {current_id} was not consumed within a turn"
        )));
    };
    let turn_id = row_str(&row.values, 0, "turn/start data.turn_id")?.to_owned();

    let ended = source
        .read(
            branch,
            single_row_query(
                None,
                Some(through),
                QueryFilter::And {
                    conditions: vec![
                        field_in("kind", vec![json!("turn/end")]),
                        field_in("data.turn_id", vec![json!(&turn_id)]),
                    ],
                },
                &["position.sequence", "data", "create_at"],
                QueryPick::Last,
            ),
        )
        .await?;
    let mut rows = expect_rows(ended.result, "turn/end")?;
    let Some(row) = rows.pop() else {
        return Ok(InputResultReply::Running {
            input_id: current_id,
            turn_id,
        });
    };
    let end_seq = row_u64(&row.values, 0, "turn/end position.sequence")?;
    if end_seq <= consumed_seq {
        return Err(AgentError::InvalidInput(format!(
            "input {current_id} was not consumed within a turn"
        )));
    }
    let at = row_u64(&row.values, 2, "turn/end create_at")?;
    let data = row_value(&row.values, 1, "turn/end data")?.clone();
    let TurnEndData { turn_id, outcome } = serde_json::from_value(data).map_err(|error| {
        AgentError::fault("InputResult", format!("invalid turn/end data: {error}"))
    })?;
    let failure_kind = if let TurnOutcome::Failed { error } = &outcome {
        let model_end = source
            .read(
                branch,
                single_row_query(
                    None,
                    Some(through),
                    QueryFilter::And {
                        conditions: vec![
                            field_in("kind", vec![json!("step/model-output-end")]),
                            field_in("data.turn_id", vec![json!(&turn_id)]),
                        ],
                    },
                    &["data.status", "data.error", "data.failure.kind"],
                    QueryPick::Last,
                ),
            )
            .await?;
        let rows = expect_rows(model_end.result, "step/model-output-end")?;
        rows.first().and_then(|row| {
            (row_str(&row.values, 0, "status").ok()? == "failed"
                && row_str(&row.values, 1, "error").unwrap_or("") == error)
                .then(|| row_value(&row.values, 2, "failure").ok())
                .flatten()
                .and_then(|value| serde_json::from_value::<ModelFailureKind>(value.clone()).ok())
        })
    } else {
        None
    };

    Ok(InputResultReply::Ended {
        input_id: current_id,
        turn_id,
        at,
        outcome,
        failure_kind,
    })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Params {
    #[serde(rename = "sessionId")]
    _session_id: String,
    branch_id: String,
    through: Option<u64>,
    turn_id: Option<String>,
    input_id: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DeletedInput {
    branch_id: String,
    through: u64,
    turn: (),
    output: (),
    input_deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    replaced_by: Option<String>,
}

pub struct LoopMethodsPlugin {
    tree: Key<TimelineTree>,
    methods: Key<SessionMethods>,
}
impl LoopMethodsPlugin {
    pub fn new(names: &Names<'_>) -> std::result::Result<Self, Error> {
        Ok(Self {
            tree: names.key()?,
            methods: names.key()?,
        })
    }
}
impl DynPlugin for LoopMethodsPlugin {
    fn name(&self) -> &str {
        "LoopMethods"
    }
    fn injects(&self) -> Vec<TypeKey> {
        vec![self.tree.erase(), self.methods.erase()]
    }
    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        Box::pin(async move {
            let tree = ctx.require_at(&self.tree)?;
            let methods = ctx.require_at(&self.methods)?;
            let handler: crate::methods::Handler = Arc::new(move |call, cancel, _| {
                let tree = tree.clone();
                Box::pin(async move {
                    let p: Params = params(call.params)?;
                    if p.turn_id.is_some() && p.input_id.is_some() {
                        return Err(RpcError::invalid(
                            "turnId and inputId are mutually exclusive",
                        ));
                    }
                    if p.turn_id.as_ref().is_some_and(String::is_empty)
                        || p.input_id.as_ref().is_some_and(String::is_empty)
                    {
                        return Err(RpcError::invalid(
                            "A turn or input identity must be nonempty",
                        ));
                    }
                    let mut through = p.through;
                    let mut turn_id = p.turn_id.clone();
                    if let Some(input_id) = &p.input_id {
                        let consumed = input_transition_query(
                            None,
                            through,
                            input_id,
                            &["kind", "position.sequence"],
                        );
                        let found = tokio::select! {
                            _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                            result = tree.read(p.branch_id.clone(), consumed) => result?,
                        };
                        through = Some(found.through);
                        let QueryOutput::Rows { rows } = found.result else {
                            unreachable!("consumed input position")
                        };
                        let Some(row) = rows.first() else {
                            return Ok(
                                json!({"branchId":p.branch_id,"through":found.through,"turn":null,"output":null}),
                            );
                        };
                        let [
                            QueryValue::Value { value: kind },
                            QueryValue::Value { value: position },
                        ] = row.values.as_slice()
                        else {
                            unreachable!("input terminal position")
                        };
                        if kind == "input/deleted" {
                            let deleted = position.as_u64().expect("deleted input sequence");
                            let lookup = super::input_queue::input_replacements(
                                &tree,
                                &p.branch_id,
                                deleted,
                            );
                            let mut links = tokio::select! {
                                _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                                result = lookup => result?,
                            };
                            return crate::methods::reply(DeletedInput {
                                branch_id: p.branch_id,
                                through: found.through,
                                turn: (),
                                output: (),
                                input_deleted: true,
                                replaced_by: links.remove(&deleted),
                            });
                        }
                        let opened = tokio::select! {
                            _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                            result = tree.read(
                                p.branch_id.clone(),
                                turn_start_before_query(
                                    position.as_u64().expect("consumed input sequence"),
                                ),
                            ) => result?,
                        };
                        let QueryOutput::Rows { rows } = opened.result else {
                            unreachable!("input turn identity")
                        };
                        let Some(row) = rows.first() else {
                            return Err(AgentError::fault(
                                "LoopMethods",
                                "consumed input has no turn start",
                            )
                            .into());
                        };
                        let [QueryValue::Value { value: id }] = row.values.as_slice() else {
                            unreachable!("input turn identity")
                        };
                        turn_id = Some(id.as_str().expect("turn identity").into());
                    }
                    let mut conditions = vec![QueryFilter::In {
                        value: QueryOperand::Field {
                            path: "kind".into(),
                        },
                        values: vec![json!("turn/start"), json!("turn/end")],
                    }];
                    if let Some(id) = &turn_id {
                        conditions.push(QueryFilter::In {
                            value: QueryOperand::Field {
                                path: "data.turn_id".into(),
                            },
                            values: vec![json!(id)],
                        });
                    }
                    let query = TimelineQuery {
                        scope: TimelineQueryScope::Branch,
                        from: None,
                        through,
                        include_publishing: false,
                        query: QuerySpec {
                            filter: Some(QueryFilter::And { conditions }),
                            select: QuerySelect::Fields {
                                fields: ["kind", "position.sequence", "data"]
                                    .map(String::from)
                                    .to_vec(),
                            },
                            group_by: vec![],
                            pick: None,
                            order_by: vec![QueryOrder {
                                key: QueryOrderKey::Position,
                                direction: TimelineQueryDirection::Descending,
                            }],
                        },
                        page: Some(QueryPage {
                            limit: NonZeroU64::MIN,
                            after: None,
                        }),
                    };
                    let result = tokio::select! {
                        _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                        result = tree.read(p.branch_id.clone(), query) => result?,
                    };
                    let QueryOutput::Rows { rows } = result.result else {
                        unreachable!("turn fields")
                    };
                    let turn = rows.into_iter().next().map(|row| {
                        let [QueryValue::Value { value: kind }, QueryValue::Value { value: sequence }, QueryValue::Value { value: data }] = <[_;3]>::try_from(row.values).expect("turn boundary fields") else { unreachable!("turn boundary") };
                        if kind == "turn/end" {
                            let ended:dim_agent_types::TurnEndData = serde_json::from_value(data).expect("turn end contract");
                            json!({"turnId":ended.turn_id,"sequence":sequence,"ended":true,"outcome":ended.outcome})
                        } else {
                            let started:dim_agent_types::TurnStartData = serde_json::from_value(data).expect("turn start contract");
                            json!({"turnId":started.turn_id,"sequence":sequence,"ended":false})
                        }
                    });
                    let mut output = None;
                    if let Some(turn) = &turn
                        && turn["ended"] == false
                        && p.turn_id.is_none()
                        && p.input_id.is_none()
                    {
                        let mut request = TimelineQuery {
                            scope: TimelineQueryScope::Branch,
                            from: None,
                            through: Some(result.through),
                            include_publishing: false,
                            query: QuerySpec {
                                filter: Some(QueryFilter::And {
                                    conditions: vec![
                                        QueryFilter::In {
                                            value: QueryOperand::Field {
                                                path: "kind".into(),
                                            },
                                            values: vec![json!("step/model-start")],
                                        },
                                        QueryFilter::In {
                                            value: QueryOperand::Field {
                                                path: "data.turn_id".into(),
                                            },
                                            values: vec![turn["turnId"].clone()],
                                        },
                                        QueryFilter::Not {
                                            condition: Box::new(QueryFilter::Exists {
                                                condition: Box::new(QueryFilter::And {
                                                    conditions: vec![
                                                        QueryFilter::In {
                                                            value: QueryOperand::Field {
                                                                path: "kind".into(),
                                                            },
                                                            values: vec![json!(
                                                                "step/model-output-end"
                                                            )],
                                                        },
                                                        QueryFilter::Compare {
                                                            left: QueryOperand::Field {
                                                                path: "data.request_id".into(),
                                                            },
                                                            comparison: QueryComparison::Eq,
                                                            right: QueryOperand::Outer {
                                                                path: "data.request_id".into(),
                                                            },
                                                        },
                                                    ],
                                                }),
                                            }),
                                        },
                                    ],
                                }),
                                select: QuerySelect::Fields {
                                    fields: vec!["data.request_id".into()],
                                },
                                group_by: vec![],
                                pick: Some(QueryPick::Last),
                                order_by: vec![],
                            },
                            page: Some(QueryPage {
                                limit: NonZeroU64::MIN,
                                after: None,
                            }),
                        };
                        let current = tokio::select! {
                            _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                            result = tree.read(p.branch_id.clone(), request.clone()) => result?,
                        };
                        let QueryOutput::Rows { rows } = current.result else {
                            unreachable!("request identity")
                        };
                        if let Some(row) = rows.first() {
                            let QueryValue::Value { value: id } = &row.values[0] else {
                                unreachable!("request id")
                            };
                            let mut active = dim_agent_types::ActiveOutput {
                                request_id: id.as_str().expect("request id").into(),
                                text_characters: 0,
                                thinking_characters: 0,
                            };
                            for (kind, count) in [
                                ("step/text", &mut active.text_characters),
                                ("step/thinking", &mut active.thinking_characters),
                            ] {
                                request.query.filter = Some(QueryFilter::And {
                                    conditions: vec![
                                        QueryFilter::In {
                                            value: QueryOperand::Field {
                                                path: "kind".into(),
                                            },
                                            values: vec![json!(kind)],
                                        },
                                        QueryFilter::In {
                                            value: QueryOperand::Field {
                                                path: "data.request_id".into(),
                                            },
                                            values: vec![id.clone()],
                                        },
                                    ],
                                });
                                request.query.select = QuerySelect::Characters {
                                    field: "data.delta".into(),
                                };
                                request.query.pick = None;
                                request.page = None;
                                let sum = tokio::select! {
                                    _ = cancel.cancelled() => return Err(RpcError::interrupted()),
                                    result = tree.read(p.branch_id.clone(), request.clone()) =>
                                        result?,
                                };
                                let QueryOutput::Count { count: total } = sum.result else {
                                    unreachable!("character total")
                                };
                                *count = total;
                            }
                            output = Some(active);
                        }
                    }
                    Ok(
                        json!({"branchId":p.branch_id,"through":result.through,"turn":turn,"output":output}),
                    )
                })
            });
            SessionMethods::register_handler(
                &methods,
                ctx,
                "session.turn",
                vec![MethodDecl::new(
                    "session.turn.get",
                    false,
                    Interruption::Report,
                )],
                handler,
            )?;
            Ok(Effect::Done)
        })
    }
}
