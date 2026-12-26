use crate::*;
use rutis::Ctx;
use rutis::host::{CtxHost, FiberState, FiberView, InstanceId, Key, Snapshot};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// ```compile_fail
/// use dim_agent_runtime::{Session, Timeline};
/// fn invalid(session: &Session) {
///     let _ = session.line("main").and_then(|owner| owner.service::<Timeline>());
/// }
/// ```
/// ```compile_fail
/// use dim_agent_runtime::{Session, StateCell};
/// fn invalid(session: &Session) {
///     let _ = session.line("main").and_then(|owner| owner.service::<StateCell<String>>());
/// }
/// ```
/// ```compile_fail
/// use dim_agent_runtime::{Session, TimelineLifecycle};
/// fn invalid(session: &Session) {
///     let _ = session.session_service::<dyn TimelineLifecycle>();
/// }
/// ```
/// ```compile_fail
/// use dim_agent_runtime::{Dispatcher, Session};
/// fn invalid(session: &Session) {
///     let _ = session.line("main").and_then(|owner| owner.service::<Dispatcher>());
/// }
/// ```
/// ```compile_fail
/// use dim_agent_runtime::Branch;
/// ```
pub trait PublicService: Send + Sync + 'static {}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionInstanceDefinition {
    pub group: String,
    pub definition_id: String,
    pub instance_data: serde_json::Value,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionInstance {
    pub instance_id: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionInstanceError {
    #[error("{0}")]
    Create(String),
    #[error("{0}")]
    NotReady(String),
    #[error("{0}")]
    Cleanup(String),
}

pub struct SessionLoader {
    loader: rutis_loader::Loader,
    anchor: Ctx,
    parent_group: Option<&'static str>,
    extension_groups: std::sync::Arc<[String]>,
    instances: std::sync::Mutex<std::collections::HashMap<u64, rutis::host::FiberView>>,
    startup_timeout: Duration,
    closing: CancellationToken,
}
#[rutis::service]
impl SessionLoader {
    pub fn new(
        loader: rutis_loader::Loader,
        anchor: Ctx,
        parent_group: Option<&'static str>,
        extension_groups: std::sync::Arc<[String]>,
        startup_timeout: Duration,
        closing: CancellationToken,
    ) -> Self {
        Self {
            loader,
            anchor,
            parent_group,
            extension_groups,
            instances: Default::default(),
            startup_timeout,
            closing,
        }
    }

    pub async fn create(
        &self,
        definition: SessionInstanceDefinition,
    ) -> std::result::Result<SessionInstance, SessionInstanceError> {
        let group = definition.group.clone();
        if self
            .loader
            .get(&group)
            .is_some_and(|row| row.parent.as_deref() != self.parent_group)
        {
            return Err(SessionInstanceError::Create(format!(
                "instance group {group} is outside the loader scope"
            )));
        }
        let created = self
            .loader
            .create_instance(&self.anchor, &group)
            .with(self.anchor.instance())
            .with(definition)
            .await
            .map_err(|error| SessionInstanceError::Create(error.to_string()))?;
        let instance = SessionInstance {
            instance_id: created.plugin.0,
        };
        self.instances
            .lock()
            .unwrap()
            .insert(instance.instance_id, created.view);
        if self.extension_groups.contains(&group) {
            let deadline = tokio::time::Instant::now() + self.startup_timeout;
            for (row, state) in &created.report {
                if matches!(state, rutis_loader::edit::InstanceResult::Active) {
                    continue;
                }
                let view = if matches!(state, rutis_loader::edit::InstanceResult::Waiting) {
                    created
                        .rows
                        .iter()
                        .find(|(id, _)| id == row)
                        .map(|(_, view)| view)
                } else {
                    None
                };
                let Some(view) = view else {
                    self.remove(instance).await?;
                    return Err(SessionInstanceError::NotReady(format!("{row}: {state:?}")));
                };
                if let Err(error) = settled(row, view, &self.closing, &self.anchor, deadline).await
                {
                    self.remove(instance).await?;
                    return Err(error);
                }
            }
        }
        Ok(instance)
    }

    pub async fn remove(
        &self,
        instance: SessionInstance,
    ) -> std::result::Result<(), SessionInstanceError> {
        let view = self
            .instances
            .lock()
            .unwrap()
            .get(&instance.instance_id)
            .cloned();
        if let Some(view) = view {
            let result = view.shutdown().await;
            self.instances.lock().unwrap().remove(&instance.instance_id);
            result.map_err(|error| SessionInstanceError::Cleanup(error.to_string()))?;
            if let Some(error) = view.state().error {
                return Err(SessionInstanceError::Cleanup(error.to_string()));
            }
        }
        Ok(())
    }
}

async fn settled(
    row: &str,
    view: &FiberView,
    closing: &CancellationToken,
    anchor: &Ctx,
    deadline: tokio::time::Instant,
) -> std::result::Result<(), SessionInstanceError> {
    let anchor_stopped = anchor.cancellation_token();
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let running = view.running(remaining);
    tokio::pin!(running);
    let mut states = view.watch();
    let reason = tokio::select! {
        biased;
        _ = closing.cancelled() => "session closing".to_owned(),
        _ = anchor_stopped.cancelled() => "session closing".to_owned(),
        state = stopped(&mut states) => state.to_owned(),
        result = &mut running => match result {
            Ok(()) => return Ok(()),
            Err(error) => error.to_string(),
        },
    };
    Err(SessionInstanceError::NotReady(format!("{row}: {reason}")))
}

async fn stopped(states: &mut tokio::sync::watch::Receiver<Snapshot>) -> &'static str {
    loop {
        let state = states.borrow_and_update().state;
        if state == FiberState::Disposed {
            return "disposed before it settled";
        }
        if states.changed().await.is_err() {
            return "disposed before it settled";
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SessionScopeId {
    pub instance: InstanceId,
}
impl SessionScopeId {
    pub fn key<T: ?Sized + 'static>(&self) -> Key<T> {
        Key::of().instance(self.instance)
    }
}

pub(crate) static SCOPES: OnceLock<
    Mutex<std::collections::HashMap<rutis::host::InstanceId, Weak<SessionScope>>>,
> = OnceLock::new();

impl SessionScope {
    pub(crate) fn register(scope: &Arc<Self>, instance: rutis::host::InstanceId) {
        SCOPES
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
            .expect("session scopes")
            .insert(instance, Arc::downgrade(scope));
    }

    pub fn from_ctx(ctx: &Ctx) -> Option<Arc<Self>> {
        use rutis::host::CtxHost;
        let instance = ctx.instance();
        let mut scopes = SCOPES
            .get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            .lock()
            .expect("session scopes");
        let scope = scopes.get(&instance)?.upgrade();
        if scope.is_none() {
            scopes.remove(&instance);
        }
        scope
    }
}

pub(crate) fn unregister_session_scope(instance: InstanceId) {
    if let Some(scopes) = SCOPES.get() {
        scopes.lock().expect("session scopes").remove(&instance);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BranchScope {
    pub session: SessionScopeId,
    pub instance: InstanceId,
}
impl BranchScope {
    pub fn key<T: ?Sized + 'static>(&self) -> Key<T> {
        Key::of().instance(self.instance)
    }
}
impl PublicService for SessionConfig {}

#[cfg(test)]
mod tests {
    use super::*;
    use rutis::Plugin;

    struct Ready;
    impl Plugin for Ready {
        type Deps = ();
        fn name(&self) -> &str {
            "test.ready"
        }
        async fn apply(&self, _: &Ctx, (): Self::Deps) -> rutis::Result {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_disposed_row_is_refused_at_once() {
        let root = Ctx::root().unwrap();
        let view = root.plugin(Ready);
        crate::wait_active(
            &root,
            std::slice::from_ref(&view),
            Duration::from_secs(10),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        view.shutdown().await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            settled(
                "test.ready",
                &view,
                &CancellationToken::new(),
                &root,
                tokio::time::Instant::now() + Duration::from_secs(3600),
            ),
        )
        .await
        .expect("a disposed row is refused without waiting")
        .expect_err("a disposed row is not ready");
        assert!(
            matches!(&error, SessionInstanceError::NotReady(reason) if reason.contains("disposed")),
            "{error:?}"
        );
    }
}
