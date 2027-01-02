use crate::{
    engine::STOP_TIME_REASON,
    methods::Shared,
    runs::{Delivery, DeliveryState, RunOutcome, RunOutcomeStatus, SchedulerError, stamp},
    storage::REFRESH_TIMEOUT,
};
use dim_agent_capabilities::{InputResultReply, InputResultRequest, SessionsErrorKind};
use dim_agent_runtime::{CAPABILITY_RELOADING, TIMELINE_CLOSED};
use dim_agent_types::{ModelFailureKind, TurnOutcome};
use futures_util::stream::{self, StreamExt};
use jiff::Timestamp;
use std::{collections::HashMap, sync::Arc};
use tokio_util::sync::CancellationToken;

const OUTCOME_CONCURRENCY: usize = 8;

#[derive(Default)]
pub(crate) struct OwedState {
    pub(crate) runs: HashMap<String, Delivery>,
    checking: HashMap<(String, String), bool>,
}

pub(crate) struct OutcomeObserver(pub(crate) Arc<Shared>);

impl OutcomeObserver {
    pub(crate) fn branch_activity(&self, session_id: String, branch_id: String) {
        if self.0.stop.is_cancelled() {
            return;
        }
        let key = (session_id, branch_id);
        let spawn = {
            let mut state = self.0.owed.lock().unwrap();
            if !state.runs.values().any(|run| branch_matches(run, &key)) {
                return;
            }
            match state.checking.get_mut(&key) {
                Some(dirty) => {
                    *dirty = true;
                    false
                }
                None => {
                    state.checking.insert(key.clone(), true);
                    true
                }
            }
        };
        if spawn {
            let owner = self.0.clone();
            self.0.spawn_outcome_check(async move {
                run_branch_check(owner, key).await;
            });
        }
    }
}

fn is_trackable(run: &Delivery) -> bool {
    run.state == DeliveryState::Delivered
        && run.session_id.is_some()
        && run.branch_id.is_some()
        && run.input_event_id.is_some()
}

pub(crate) fn owe_run(shared: &Arc<Shared>, run: Delivery) {
    if !is_trackable(&run) || shared.stop.is_cancelled() {
        return;
    }
    {
        let mut state = shared.owed.lock().unwrap();
        if state.runs.contains_key(&run.run_id) {
            return;
        }
        state.runs.insert(run.run_id.clone(), run.clone());
    }
    let owner = shared.clone();
    shared.spawn_outcome_check(async move {
        check_owed(&owner, [run]).await;
    });
}

async fn check_owed(shared: &Arc<Shared>, runs: impl IntoIterator<Item = Delivery>) {
    let cancel = CancellationToken::new();
    let _ = lookup_batch(shared, runs, &cancel, |run, result| match result {
        LookupResult::Outcome(outcome) if outcome.status != RunOutcomeStatus::Pending => {
            let owed = shared.owed.lock().unwrap().runs.remove(&run.run_id);
            if let Some(owed) = owed {
                shared.notify_run(&owed, Some(&outcome));
            }
        }
        LookupResult::Gone => {
            shared.owed.lock().unwrap().runs.remove(&run.run_id);
        }
        LookupResult::Outcome(_) | LookupResult::Failed => {}
    })
    .await;
}

fn branch_matches(run: &Delivery, key: &(String, String)) -> bool {
    run.session_id.as_deref() == Some(key.0.as_str())
        && run.branch_id.as_deref() == Some(key.1.as_str())
}

async fn run_branch_check(shared: Arc<Shared>, key: (String, String)) {
    loop {
        let candidates: Vec<Delivery> = {
            let mut state = shared.owed.lock().unwrap();
            let dirty = state.checking.get(&key).copied().unwrap_or(false);
            let runs: Vec<_> = if shared.stop.is_cancelled() || !dirty {
                Vec::new()
            } else {
                state
                    .runs
                    .values()
                    .filter(|run| branch_matches(run, &key))
                    .cloned()
                    .collect()
            };
            if runs.is_empty() {
                state.checking.remove(&key);
                return;
            }
            state.checking.insert(key.clone(), false);
            runs
        };
        check_owed(&shared, candidates).await;
    }
}

pub(crate) async fn resolve_outcomes(
    shared: &Arc<Shared>,
    runs: &[&Delivery],
    cancel: &CancellationToken,
) -> Result<HashMap<String, RunOutcome>, SchedulerError> {
    let mut resolved = HashMap::new();
    lookup_batch(
        shared,
        runs.iter().copied().cloned(),
        cancel,
        |run, result| {
            if let LookupResult::Outcome(outcome) = result {
                resolved.insert(run.run_id, outcome);
            }
        },
    )
    .await?;
    Ok(resolved)
}

enum LookupResult {
    Outcome(RunOutcome),
    Gone,
    Failed,
}

async fn lookup_run(shared: &Shared, run: &Delivery) -> LookupResult {
    let (Some(session_id), Some(branch_id), Some(input_id)) = (
        run.session_id.as_deref(),
        run.branch_id.as_deref(),
        run.input_event_id.as_deref(),
    ) else {
        return LookupResult::Failed;
    };
    #[cfg(feature = "testing")]
    if let Some(holds) = &shared.holds {
        holds.before_outcome_query().await;
        if holds.take_outcome_query_failure() {
            return LookupResult::Failed;
        }
    }
    #[cfg(feature = "testing")]
    shared
        .outcome_queries
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let reply = shared
        .sessions
        .input_result(InputResultRequest {
            session_id: session_id.to_owned(),
            branch_id: branch_id.to_owned(),
            input_id: input_id.to_owned(),
        })
        .await;
    #[cfg(feature = "testing")]
    if let Some(holds) = &shared.holds {
        holds.after_outcome_query().await;
    }
    match reply {
        Ok(reply) => LookupResult::Outcome(map_outcome(reply)),
        Err(error)
            if matches!(
                error.kind(),
                SessionsErrorKind::SessionClosed | SessionsErrorKind::BranchMissing
            ) =>
        {
            LookupResult::Gone
        }
        Err(error) => {
            tracing::warn!(
                session_id,
                branch_id,
                input_id,
                %error,
                "scheduled run outcome lookup failed"
            );
            LookupResult::Failed
        }
    }
}

async fn lookup_batch(
    shared: &Arc<Shared>,
    runs: impl IntoIterator<Item = Delivery>,
    cancel: &CancellationToken,
    mut on_result: impl FnMut(Delivery, LookupResult),
) -> Result<(), SchedulerError> {
    let eligible: Vec<Delivery> = runs.into_iter().filter(is_trackable).collect();
    if eligible.is_empty() {
        return Ok(());
    }
    let drain = async {
        let mut stream = stream::iter(eligible)
            .map(|run| async move {
                let result = lookup_run(shared, &run).await;
                (run, result)
            })
            .buffer_unordered(OUTCOME_CONCURRENCY);
        while let Some((run, result)) = stream.next().await {
            on_result(run, result);
        }
    };
    tokio::select! {
        biased;
        _ = shared.stop.cancelled() => {
            return Err(SchedulerError::service_reloading("Scheduler is closing"));
        }
        _ = cancel.cancelled() => {
            return Err(SchedulerError::cancelled("scheduled run outcome lookup cancelled"));
        }
        timed = tokio::time::timeout(REFRESH_TIMEOUT, drain) => {
            if timed.is_err() {
                tracing::warn!("scheduled run outcome lookup timed out");
            }
        }
    }
    Ok(())
}

fn map_outcome(reply: InputResultReply) -> RunOutcome {
    match reply {
        InputResultReply::Queued { .. } | InputResultReply::Running { .. } => RunOutcome::pending(),
        InputResultReply::Withdrawn { at, .. } => RunOutcome {
            status: RunOutcomeStatus::Stopped,
            turn_id: None,
            finished_at: Some(event_timestamp(at)),
            reason_code: None,
        },
        InputResultReply::Ended {
            turn_id,
            at,
            outcome,
            failure_kind,
            ..
        } => {
            let (status, reason_code) = match outcome {
                TurnOutcome::Completed { reason } => (
                    RunOutcomeStatus::Completed,
                    (reason == "output_limit").then(|| "output_limit".to_owned()),
                ),
                TurnOutcome::Failed { error } if error == CAPABILITY_RELOADING => {
                    (RunOutcomeStatus::Interrupted, None)
                }
                TurnOutcome::Failed { .. } => (
                    RunOutcomeStatus::Failed,
                    Some(
                        failure_kind
                            .unwrap_or(ModelFailureKind::Unknown)
                            .keyword()
                            .to_owned(),
                    ),
                ),
                TurnOutcome::Cancelled { reason } => (
                    if reason == STOP_TIME_REASON {
                        RunOutcomeStatus::TimeLimit
                    } else if reason == TIMELINE_CLOSED || reason == CAPABILITY_RELOADING {
                        RunOutcomeStatus::Interrupted
                    } else {
                        RunOutcomeStatus::Stopped
                    },
                    None,
                ),
            };
            RunOutcome {
                status,
                turn_id: Some(turn_id),
                finished_at: Some(event_timestamp(at)),
                reason_code,
            }
        }
    }
}

fn event_timestamp(create_at_ms: u64) -> String {
    let timestamp = i64::try_from(create_at_ms)
        .ok()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .unwrap_or(Timestamp::UNIX_EPOCH);
    stamp(timestamp)
}
