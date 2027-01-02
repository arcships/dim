use crate::outcome::OutcomeObserver;
use dim_agent_runtime::{BranchLifecycle, Dispatcher, Names, SessionLifecycle};
use rutis::Ctx;
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, Key, TypeKey};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const KEYS: &[&str] = &["turn/end", "input/deleted"];

pub struct SchedulerBranch {
    observer: Key<OutcomeObserver>,
    dispatcher: Key<Dispatcher>,
    lifecycle: Key<BranchLifecycle>,
    session: Key<SessionLifecycle>,
}

impl SchedulerBranch {
    pub fn new(names: &Names<'_>) -> rutis::Result<Self> {
        Ok(Self {
            observer: Key::of(),
            dispatcher: names.key()?,
            lifecycle: names.key()?,
            session: names.key()?,
        })
    }
}

impl DynPlugin for SchedulerBranch {
    fn name(&self) -> &str {
        "SchedulerBranch"
    }

    fn injects(&self) -> Vec<TypeKey> {
        vec![
            self.observer.erase(),
            self.dispatcher.erase(),
            self.lifecycle.erase(),
            self.session.erase(),
        ]
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
        Box::pin(async move {
            let observer = ctx.require_at(&self.observer)?;
            let dispatcher = ctx.require_at(&self.dispatcher)?;
            let lifecycle = ctx.require_at(&self.lifecycle)?;
            let session = ctx.require_at(&self.session)?;
            let identity = lifecycle.identity();
            let session_id = identity.session_id;
            let branch_id = identity.branch_id;
            let active = Arc::new(AtomicBool::new(false));
            let listen_active = active.clone();
            let listen_observer = observer.clone();
            let listen_session_id = session_id.clone();
            let listen_branch_id = branch_id.clone();
            dispatcher.listen(
                ctx,
                "SchedulerBranch".into(),
                KEYS.iter().map(|&key| key.into()).collect(),
                Arc::new(move |event| {
                    if event.parent_call_id.is_none() && listen_active.load(Ordering::Acquire) {
                        listen_observer
                            .branch_activity(listen_session_id.clone(), listen_branch_id.clone());
                    }
                    Box::pin(async { Ok(()) })
                }),
            )?;
            let stop = CancellationToken::new();
            let gate_stop = stop.clone();
            let tasks = TaskTracker::new();
            tasks.spawn(async move {
                let branch_ok = tokio::select! {
                    biased;
                    _ = gate_stop.cancelled() => false,
                    activated = lifecycle.activated() => activated,
                };
                if !branch_ok {
                    return;
                }
                let session_ok = tokio::select! {
                    biased;
                    _ = gate_stop.cancelled() => false,
                    activated = session.activated() => activated,
                };
                if !session_ok {
                    return;
                }
                active.store(true, Ordering::Release);
                observer.branch_activity(session_id, branch_id);
            });
            ctx.effect(move || async move {
                stop.cancel();
                tasks.close();
                tasks.wait().await;
                Ok(())
            })?;
            Ok(Effect::Done)
        })
    }
}
