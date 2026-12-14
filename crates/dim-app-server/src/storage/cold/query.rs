use super::{
    BranchManifest, EventBlockMeta, TrigramBloom, load_manifest,
    read::{decode_cold_blocks, read_hot_range_sync},
};
use crate::storage::{
    codec::{CONTENT_BUDGET_BYTES, Reader},
    compact::encode_event_id,
};
use dim_agent_runtime::{
    AgentError, QueryComparison, QueryFilter, QueryOperand, QueryPage, QueryResult, QuerySpec,
    Result, StoredEvent, TimelineKey, TimelineReadScope, evaluate_timeline_query,
};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

fn filter_has_correlated(filter: &QueryFilter) -> bool {
    match filter {
        QueryFilter::Exists { .. } => true,
        QueryFilter::And { conditions } | QueryFilter::Or { conditions } => {
            conditions.iter().any(filter_has_correlated)
        }
        QueryFilter::Not { condition } | QueryFilter::Any { condition, .. } => {
            filter_has_correlated(condition)
        }
        _ => false,
    }
}

fn collect_top_conjuncts<'a>(filter: &'a QueryFilter, out: &mut Vec<&'a QueryFilter>) {
    match filter {
        QueryFilter::And { conditions } => {
            for cond in conditions {
                collect_top_conjuncts(cond, out);
            }
        }
        other => out.push(other),
    }
}

fn block_matches_conjunct(
    branch: &BranchManifest,
    meta: &EventBlockMeta,
    cond: &QueryFilter,
) -> bool {
    match cond {
        QueryFilter::Compare {
            left: QueryOperand::Field { path },
            comparison: QueryComparison::Eq,
            right: QueryOperand::Value { value },
        } => match (path.as_str(), value) {
            ("kind", Value::String(kind)) => meta.kinds.iter().any(|k| k == kind),
            ("id", Value::String(id)) => {
                let (flag, bytes) = encode_event_id(id);
                branch.event_ids.iter().any(|entry| {
                    entry.seq >= meta.first_seq
                        && entry.seq <= meta.last_seq
                        && entry.uuid == flag as u8
                        && entry.id == bytes
                })
            }
            ("data.request_id", Value::String(req)) => meta.request_ids.iter().any(|r| r == req),
            ("context.render", Value::Bool(true)) => meta.has_context_render,
            ("context.state", Value::Bool(true)) => meta.has_context_state,
            _ => true,
        },
        QueryFilter::In {
            value: QueryOperand::Field { path },
            values,
        } => match path.as_str() {
            "kind" => values
                .iter()
                .filter_map(Value::as_str)
                .any(|kind| meta.kinds.iter().any(|k| k == kind)),
            "id" => values.iter().filter_map(Value::as_str).any(|id| {
                let (flag, bytes) = encode_event_id(id);
                branch.event_ids.iter().any(|entry| {
                    entry.seq >= meta.first_seq
                        && entry.seq <= meta.last_seq
                        && entry.uuid == flag as u8
                        && entry.id == bytes
                })
            }),
            _ => true,
        },
        QueryFilter::Present {
            value: QueryOperand::Field { path },
        } if path == "data.user" => meta.has_user,
        QueryFilter::TextCandidate {
            field,
            partition_by,
            terms,
        } => {
            if !TrigramBloom::has_indexable_terms(terms) {
                return true;
            }
            if field == "data" && partition_by.is_empty() {
                meta.data_bloom.might_contain_terms(terms)
            } else if field == "data.delta"
                && partition_by == &["kind".to_owned(), "data.request_id".to_owned()]
            {
                meta.delta_bloom.might_contain_terms(terms)
            } else {
                true
            }
        }
        _ => true,
    }
}

fn select_blocks_for_segment(
    branch: &BranchManifest,
    lo: u64,
    hi: u64,
    filter: Option<&QueryFilter>,
) -> Vec<u32> {
    let overlapping: Vec<&EventBlockMeta> = branch
        .blocks
        .iter()
        .filter(|b| b.last_seq >= lo && b.first_seq <= hi)
        .collect();
    let Some(filter) = filter else {
        return overlapping.iter().map(|b| b.block_id).collect();
    };
    if filter_has_correlated(filter) {
        return overlapping.iter().map(|b| b.block_id).collect();
    }
    let mut conjuncts = Vec::new();
    collect_top_conjuncts(filter, &mut conjuncts);

    let mut matched_req_partitions: Option<BTreeSet<String>> = None;
    for cond in &conjuncts {
        if let QueryFilter::TextCandidate {
            field,
            partition_by,
            terms,
        } = cond
            && field == "data.delta"
            && partition_by == &["kind".to_owned(), "data.request_id".to_owned()]
            && TrigramBloom::has_indexable_terms(terms)
        {
            let mut reqs = BTreeSet::new();
            for meta in &overlapping {
                if meta.delta_bloom.might_contain_terms(terms) {
                    reqs.extend(meta.request_ids.iter().cloned());
                }
            }
            matched_req_partitions = Some(match matched_req_partitions {
                Some(prev) => prev.intersection(&reqs).cloned().collect(),
                None => reqs,
            });
        }
    }

    overlapping
        .into_iter()
        .filter(|meta| {
            conjuncts.iter().all(|cond| match cond {
                QueryFilter::TextCandidate {
                    field,
                    partition_by,
                    ..
                } if field == "data.delta"
                    && partition_by == &["kind".to_owned(), "data.request_id".to_owned()] =>
                {
                    match &matched_req_partitions {
                        Some(reqs) => meta.request_ids.iter().any(|r| reqs.contains(r)),
                        None => true,
                    }
                }
                other => block_matches_conjunct(branch, meta, other),
            })
        })
        .map(|b| b.block_id)
        .collect()
}

pub(crate) fn execute_cold_or_hybrid_query(
    connection: &Connection,
    scope: &TimelineReadScope,
    query: &QuerySpec,
    page: Option<&QueryPage>,
    reader: &mut Reader,
    cancel: &CancellationToken,
) -> Result<Option<QueryResult>> {
    let Some(manifest) = load_manifest(connection, &scope.key.session_id)? else {
        return Ok(None);
    };
    let touches_cold = scope
        .segments
        .iter()
        .any(|seg| manifest.sealed_head(&seg.branch_id) > 0);
    if !touches_cold {
        return Ok(None);
    }

    if let Some(filter) = &query.filter {
        let mut conjuncts = Vec::new();
        collect_top_conjuncts(filter, &mut conjuncts);
        let non_correlated: Vec<&QueryFilter> = conjuncts
            .into_iter()
            .filter(|c| !filter_has_correlated(c))
            .collect();
        let has_hot_or_tail = scope.segments.iter().any(|seg| {
            !seg.tail.is_empty() || seg.stored_through > manifest.sealed_head(&seg.branch_id)
        });
        if !has_hot_or_tail && !non_correlated.is_empty() {
            let synthetic = QueryFilter::And {
                conditions: non_correlated.into_iter().cloned().collect(),
            };
            let any_candidate = scope.segments.iter().any(|seg| {
                manifest.branch(&seg.branch_id).is_some_and(|branch| {
                    !select_blocks_for_segment(
                        branch,
                        seg.from,
                        seg.through.min(seg.stored_through),
                        Some(&synthetic),
                    )
                    .is_empty()
                })
            });
            if !any_candidate {
                let empty: Vec<&[StoredEvent]> = vec![&[]; scope.segments.len()];
                return Ok(Some(evaluate_timeline_query(&empty, scope, query, page)?));
            }
        }
    }

    let mut per_segment: Vec<Vec<StoredEvent>> = Vec::with_capacity(scope.segments.len());
    for seg in &scope.segments {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled("Timeline query cancelled".into()));
        }
        let limit_hi = seg.through.min(seg.stored_through);
        if limit_hi < seg.from {
            per_segment.push(Vec::new());
            continue;
        }
        let sealed_head = manifest.sealed_head(&seg.branch_id);
        let mut seg_events = Vec::new();
        if sealed_head > 0
            && seg.from <= sealed_head
            && let Some(branch) = manifest.branch(&seg.branch_id)
        {
            let cold_hi = limit_hi.min(sealed_head);
            let block_ids =
                select_blocks_for_segment(branch, seg.from, cold_hi, query.filter.as_ref());
            let mut cold_reader = Reader::new(CONTENT_BUDGET_BYTES);
            seg_events.extend(decode_cold_blocks(
                connection,
                &scope.key.session_id,
                &manifest,
                &block_ids,
                &(seg.from..=cold_hi),
                &mut cold_reader,
            )?);
        }
        if limit_hi > sealed_head {
            let hot_lo = seg.from.max(sealed_head + 1);
            let key = TimelineKey {
                session_id: scope.key.session_id.clone(),
                branch_id: seg.branch_id.clone(),
            };
            seg_events.extend(read_hot_range_sync(
                connection,
                reader,
                &key,
                &(hot_lo..=limit_hi),
            )?);
        }
        per_segment.push(seg_events);
    }

    let slices: Vec<&[StoredEvent]> = per_segment.iter().map(Vec::as_slice).collect();
    let result = evaluate_timeline_query(&slices, scope, query, page)?;
    Ok(Some(result))
}
