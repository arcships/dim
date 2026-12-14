use std::sync::Arc;
use std::time::Duration;

use rutis::Ctx;
use rutis::host::CtxHost;
use rutis_bridge::Session;
use rutis_bridge::channel::{Channel, PeerId};
use rutis_bridge::session::host_key;

use super::registry::{EndpointRegistry, Published};

pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

pub(crate) const ADMISSION_GRACE: Duration = Duration::from_secs(10);

pub(crate) struct ShutdownOnDrop {
    root: Option<Ctx>,
}

impl ShutdownOnDrop {
    pub(crate) fn new(root: Ctx) -> Self {
        Self { root: Some(root) }
    }

    pub(crate) fn disarm(mut self) {
        self.root = None;
    }
}

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            shutdown_detached(root);
        }
    }
}

pub(crate) async fn serve_connection(
    kernel_root: Ctx,
    kernel_id: PeerId,
    endpoint: String,
    registry: Arc<EndpointRegistry>,
    channel: Channel,
    admission_open: tokio_util::sync::CancellationToken,
) -> Result<rutis::host::FiberView, ServeError> {
    let closer = channel.closer.clone();
    let peer_root = Ctx::root_with(kernel_root.handle().clone());
    let guard = ShutdownOnDrop::new(peer_root.clone());
    let registered = registry
        .connect(&endpoint, peer_root.clone(), closer, move || {
            !admission_open.is_cancelled()
        })
        .map_err(ServeError::registration)?;
    for root in registered.replaced.roots {
        shutdown_detached(root);
    }
    let generation = registered.generation;
    match serve_admission(kernel_id, peer_root, &endpoint, channel, registry.clone()).await {
        Ok(session) => match registry.publish(&endpoint, generation) {
            Published::NowLive(retired) => {
                for root in retired.roots {
                    shutdown_detached(root);
                }
                watch_session_out(registry.clone(), endpoint, generation, session.clone());
                guard.disarm();
                Ok(session)
            }
            Published::NotCurrent => {
                registry.disconnect(&endpoint, generation);
                Err(ServeError::registration(format!(
                    "endpoint {endpoint} disconnected while admission completed"
                )))
            }
        },
        Err(error) => {
            registry.disconnect(&endpoint, generation);
            Err(error)
        }
    }
}

async fn serve_admission(
    kernel_id: PeerId,
    peer_root: Ctx,
    endpoint: &str,
    channel: Channel,
    registry: Arc<EndpointRegistry>,
) -> Result<rutis::host::FiberView, ServeError> {
    peer_root
        .provide(super::LocalId(kernel_id.clone()))
        .map_err(|error| {
            ServeError::setup(format!("cannot provide the kernel's peer id: {error}"))
        })?;
    let greeted = Session::handshake(&peer_root, channel)
        .await
        .map_err(ServeError::handshake)?;
    if greeted.id() != endpoint {
        return Err(ServeError::identity(format!(
            "endpoint id mismatch: the far end greeted as {:?}, not {endpoint:?}",
            greeted.id()
        )));
    }
    let session = peer_root.plugin(greeted);
    session.running(ADMISSION_GRACE).await.map_err(|error| {
        ServeError::setup(format!("the endpoint session cannot start: {error}"))
    })?;
    await_exports(&peer_root, endpoint, &registry).await?;
    Ok(session)
}

async fn wait_session_state(session: &rutis::host::FiberView) {
    let mut states = session.watch();
    loop {
        let state = states.borrow_and_update().state;
        if matches!(
            state,
            rutis::host::FiberState::Disposed | rutis::host::FiberState::Failed
        ) {
            return;
        }
        if states.changed().await.is_err() {
            return;
        }
    }
}

async fn await_exports(
    peer_root: &Ctx,
    endpoint: &str,
    registry: &EndpointRegistry,
) -> Result<(), ServeError> {
    let Some(record) = registry.record(endpoint) else {
        return Err(ServeError::registration(format!(
            "endpoint {endpoint} is no longer enrolled"
        )));
    };
    let wildcard = record.exports.iter().any(|name| name == "*");
    let names: Vec<String> = if wildcard {
        super::config::EXPORTABLE_CAPACITIES
            .iter()
            .map(|name| name.to_string())
            .collect()
    } else {
        record.exports.clone()
    };
    if names.is_empty() {
        return Ok(());
    }
    let exports_of = |name: &str| {
        peer_root
            .get_at::<dyn rutis_bridge::session::HostDispatch>(&host_key(name))
            .is_some()
    };
    if names.iter().all(|name| exports_of(name)) {
        return Ok(());
    }
    let (signal, mut arrivals) = tokio::sync::mpsc::unbounded_channel::<()>();
    let expected: Arc<Vec<String>> = Arc::new(names.clone());
    let listener = peer_root.on::<rutis::host::diagnostics::ServiceChanged>(
        move |event: Arc<rutis::host::diagnostics::ServiceChanged>,
              _call: rutis::events::Call<rutis::host::diagnostics::ServiceChanged>| {
            let signal = signal.clone();
            let expected = expected.clone();
            let name = event.key.name().map(str::to_owned);
            async move {
                if name.is_some_and(|name| expected.contains(&name)) {
                    let _ = signal.send(());
                }
                Ok(None)
            }
        },
    )
    .map_err(|error| ServeError::setup(format!("cannot watch the endpoint's exports: {error}")))?;
    let deadline = tokio::time::sleep(ADMISSION_GRACE);
    tokio::pin!(deadline);
    #[cfg(feature = "testing")]
    let mut before_select_hold = registry.take_export_wait_hold(endpoint);
    #[cfg(feature = "testing")]
    let mut after_dispose_hold = registry.take_export_deadline_dispose_hold(endpoint);
    loop {
        if names.iter().all(|name| exports_of(name)) {
            listener.dispose().await.ok();
            return Ok(());
        }
        #[cfg(feature = "testing")]
        if let Some(hold) = before_select_hold.take() {
            hold.wait().await;
        }
        tokio::select! {
            biased;
            arrived = arrivals.recv() => {
                if arrived.is_none() {
                    listener.dispose().await.ok();
                    return Err(ServeError::setup(
                        "the export watch ended before admission completed".to_owned(),
                    ));
                }
            }
            _ = &mut deadline => {
                let missing: Vec<&str> = names
                    .iter()
                    .filter(|name| !exports_of(name))
                    .map(String::as_str)
                    .collect();
                listener.dispose().await.ok();
                if missing.is_empty() {
                    return Ok(());
                }
                #[cfg(feature = "testing")]
                if let Some(hold) = after_dispose_hold.take() {
                    hold.wait().await;
                }
                return Err(ServeError::handshake(format!(
                    "endpoint {endpoint} exports never arrived: {}",
                    missing.join(", ")
                )));
            }
        }
    }
}

fn watch_session_out(
    registry: Arc<EndpointRegistry>,
    endpoint: String,
    generation: u64,
    session: rutis::host::FiberView,
) {
    tokio::spawn(async move {
        wait_session_state(&session).await;
        for root in registry.disconnect(&endpoint, generation).roots {
            shutdown_detached(root);
        }
    });
}

fn shutdown_detached(root: Ctx) {
    let handle = root.handle().clone();
    let shutdown = root.shutdown();
    handle.spawn(async move {
        await_shutdown_generation(shutdown).await;
    });
}

pub(crate) async fn shutdown_generation(root: &Ctx) {
    await_shutdown_generation(root.shutdown()).await;
}

async fn await_shutdown_generation<E: std::fmt::Display>(
    shutdown: impl std::future::Future<Output = Result<(), E>>,
) {
    match tokio::time::timeout(SHUTDOWN_GRACE, shutdown).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "endpoint peer root shutdown failed")
        }
        Err(_) => tracing::warn!("endpoint peer root shutdown did not finish in time"),
    }
}

#[derive(Debug)]
pub(crate) enum ServeErrorKind {
    Setup,
    Handshake,
    Identity,
    Registration,
}

pub(crate) struct ServeError {
    pub kind: ServeErrorKind,
    pub message: String,
}

impl ServeError {
    fn setup(message: impl Into<String>) -> Self {
        Self {
            kind: ServeErrorKind::Setup,
            message: message.into(),
        }
    }
    fn handshake(error: impl std::fmt::Display) -> Self {
        Self {
            kind: ServeErrorKind::Handshake,
            message: error.to_string(),
        }
    }
    fn identity(message: impl Into<String>) -> Self {
        Self {
            kind: ServeErrorKind::Identity,
            message: message.into(),
        }
    }
    fn registration(error: impl std::fmt::Display) -> Self {
        Self {
            kind: ServeErrorKind::Registration,
            message: error.to_string(),
        }
    }
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
