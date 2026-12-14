use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dim_agent_capabilities::execution_settings::{ExecutionSettings, Switches};
use dim_agent_capabilities::file_storage::FileStoragePlugin;
use dim_agent_capabilities::host_platform::{HostPlatformConfig, HostPlatformPlugin};
use dim_agent_capabilities::toolchain::ToolchainSourceHost;
use rutis::Ctx;
use rutis::host::CtxHost;
use rutis_bridge::Session;
use rutis_bridge::channel::PeerId;
use rutis_bridge::websocket::{
    Admitted, Credential, Limits, ListenerConfig, Refused, ServerTls, Trust, Upgrade, listen,
};

use super::admission::log_safe;
use super::config::{
    Backoff, Credentials, ReconnectConfig, normalize_fingerprint, tls_client_ca_file,
    tls_server_files, tls_trust_files,
};
use super::peer::shutdown_generation;

const PROTOCOL: &str = "rutis.5";

const ADMISSION_TOTAL: Duration = Duration::from_secs(45);

const DRAIN_GRACE: Duration = Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum EndpointHostError {
    #[error("invalid endpoint host configuration: {0}")]
    Invalid(String),
    #[error("endpoint host failed: {0}")]
    Runtime(String),
}

pub struct EndpointHostConfig {
    endpoint_id: PeerId,
    kernel_id: PeerId,
    link: EndpointLink,
    exports: EndpointExports,
    pub home: Option<PathBuf>,
    #[cfg(feature = "testing")]
    test_hooks: HostTestHooks,
}

#[cfg(feature = "testing")]
#[derive(Default)]
pub struct HostHold {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
    completed: tokio::sync::Notify,
}

#[cfg(feature = "testing")]
impl HostHold {
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    pub fn release(&self) {
        self.release.notify_one();
    }

    pub async fn completed(&self) {
        self.completed.notified().await;
    }

    pub(crate) async fn wait(&self) {
        self.reached.notify_one();
        self.release.notified().await;
    }

    pub(crate) fn mark_completed(&self) {
        self.completed.notify_one();
    }
}

#[cfg(feature = "testing")]
#[derive(Default)]
pub struct ListenerDeliverHold {
    reached: tokio::sync::Notify,
    completed: tokio::sync::Notify,
    released: std::sync::Mutex<bool>,
    condvar: std::sync::Condvar,
}

#[cfg(feature = "testing")]
impl ListenerDeliverHold {
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    pub async fn completed(&self) {
        self.completed.notified().await;
    }

    pub fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.condvar.notify_all();
    }

    pub(crate) fn wait_blocking(&self) {
        self.reached.notify_one();
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.condvar.wait(released).unwrap();
        }
    }

    pub(crate) fn mark_completed(&self) {
        self.completed.notify_one();
    }
}

#[cfg(feature = "testing")]
#[derive(Default)]
pub struct ListenerCounters {
    roots_created: std::sync::atomic::AtomicUsize,
    tasks_spawned: std::sync::atomic::AtomicUsize,
    published_generations: std::sync::Mutex<Vec<u64>>,
    replaced_generations: std::sync::Mutex<Vec<u64>>,
    shutdown_generations: std::sync::Mutex<Vec<u64>>,
}

#[cfg(feature = "testing")]
impl ListenerCounters {
    pub fn roots_created(&self) -> usize {
        self.roots_created.load(Ordering::SeqCst)
    }

    pub fn tasks_spawned(&self) -> usize {
        self.tasks_spawned.load(Ordering::SeqCst)
    }

    pub fn published_generations(&self) -> Vec<u64> {
        self.published_generations.lock().unwrap().clone()
    }

    pub fn replaced_generations(&self) -> Vec<u64> {
        self.replaced_generations.lock().unwrap().clone()
    }

    pub fn shutdown_generations(&self) -> Vec<u64> {
        self.shutdown_generations.lock().unwrap().clone()
    }

    pub(crate) fn record_published(&self, generation: u64) {
        self.published_generations.lock().unwrap().push(generation);
    }

    pub(crate) fn record_replaced(&self, generation: u64) {
        self.replaced_generations.lock().unwrap().push(generation);
    }

    pub(crate) fn record_shutdown(&self, generation: u64) {
        self.shutdown_generations.lock().unwrap().push(generation);
    }
}

#[cfg(feature = "testing")]
#[derive(Default)]
pub(crate) struct HostTestHooks {
    deliver_hold: std::sync::Mutex<Option<Arc<ListenerDeliverHold>>>,
    before_publish_hold: std::sync::Mutex<Option<(u64, Arc<HostHold>)>>,
    before_drain_hold: std::sync::Mutex<Option<Arc<HostHold>>>,
    counters: Arc<ListenerCounters>,
}

#[cfg(feature = "testing")]
impl HostTestHooks {
    fn take_before_publish_hold(&self, generation: u64) -> Option<Arc<HostHold>> {
        let mut slot = self.before_publish_hold.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|(target, _)| *target == generation)
        {
            slot.take().map(|(_, hold)| hold)
        } else {
            None
        }
    }
}

#[cfg(feature = "testing")]
impl EndpointHostConfig {
    pub fn hold_next_listener_deliver(&self) -> Arc<ListenerDeliverHold> {
        let hold = Arc::new(ListenerDeliverHold::default());
        *self.test_hooks.deliver_hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    pub fn hold_listener_publish(&self, generation: u64) -> Arc<HostHold> {
        let hold = Arc::new(HostHold::default());
        *self.test_hooks.before_publish_hold.lock().unwrap() = Some((generation, hold.clone()));
        hold
    }

    pub fn hold_next_listener_drain(&self) -> Arc<HostHold> {
        let hold = Arc::new(HostHold::default());
        *self.test_hooks.before_drain_hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    pub fn listener_counters(&self) -> Arc<ListenerCounters> {
        self.test_hooks.counters.clone()
    }
}

#[derive(Clone, Default)]
pub struct EndpointExports {
    pub file_roots: Option<Vec<PathBuf>>,
    pub host_platform: bool,
}

impl EndpointExports {
    pub fn for_kernel_record(exports: &[String], file_roots: Vec<PathBuf>) -> Self {
        let all = exports.iter().any(|name| name == "*");
        let has = |wanted: &str| all || exports.iter().any(|name| name == wanted);
        Self {
            file_roots: has("fsHost").then_some(file_roots),
            host_platform: has("hostPlatform"),
        }
    }
}

#[derive(Clone)]
enum EndpointLink {
    Dial {
        address: String,
        credential: Credential,
        trust: Trust,
        reconnect: ReconnectConfig,
    },
    Listen {
        bind: ListenBind,
        path: String,
        tls: Option<ServerTls>,
        kernel_credential: ListenCredential,
    },
}

#[derive(Clone)]
pub enum ListenBind {
    Numeric(std::net::SocketAddr),
    Named { host: String, port: u16 },
}

impl ListenBind {
    fn resolve(&self) -> Result<std::net::SocketAddr, EndpointHostError> {
        match self {
            Self::Numeric(bind) => Ok(*bind),
            Self::Named { host, port } => {
                use std::net::ToSocketAddrs;
                let mut resolved = (host.as_str(), *port)
                    .to_socket_addrs()
                    .map_err(|error| {
                        EndpointHostError::Invalid(format!(
                            "endpoint listen address {host}:{port}: the name does not resolve: {error}"
                        ))
                    })?
                    .collect::<Vec<_>>();
                resolved.sort_by_key(|address| !address.ip().is_loopback());
                resolved.first().copied().ok_or_else(|| {
                    EndpointHostError::Invalid(format!(
                        "endpoint listen address {host}:{port}: the name resolves to nothing"
                    ))
                })
            }
        }
    }
}

impl From<std::net::SocketAddr> for ListenBind {
    fn from(bind: std::net::SocketAddr) -> Self {
        Self::Numeric(bind)
    }
}

#[derive(Clone)]
pub enum ListenCredential {
    Bearer(String),
    CertificateFingerprint(String),
}

impl ListenCredential {
    fn matches(&self, upgrade: &Upgrade<'_>) -> bool {
        match self {
            Self::Bearer(token) => upgrade.bearer == Some(token.as_str()),
            Self::CertificateFingerprint(fingerprint) => upgrade
                .certificate
                .map(|der| super::admission::certificate_fingerprint(der) == *fingerprint)
                .unwrap_or(false),
        }
    }
}

fn split_dial_url(dial: &str) -> Result<(ListenBind, String), EndpointHostError> {
    let invalid = |message: String| EndpointHostError::Invalid(message);
    let rest = dial
        .strip_prefix("wss://")
        .or_else(|| dial.strip_prefix("ws://"))
        .unwrap_or(dial);
    let without_query = rest.split_once('?').map_or(rest, |(before, _)| before);
    let (authority, path) = match without_query.find('/') {
        Some(at) => (&without_query[..at], without_query[at..].to_owned()),
        None => (without_query, "/".to_owned()),
    };
    if let Ok(bind) = authority.parse::<std::net::SocketAddr>() {
        return Ok((ListenBind::Numeric(bind), path));
    }
    let Some((host, port)) = authority.rsplit_once(':') else {
        return Err(invalid(format!(
            "endpoint listen address of {dial:?}: no port"
        )));
    };
    let Ok(port) = port.parse::<u16>() else {
        return Err(invalid(format!(
            "endpoint listen address of {dial:?}: no numeric port"
        )));
    };
    Ok((
        ListenBind::Named {
            host: host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            port,
        },
        path,
    ))
}

impl EndpointHostConfig {
    pub fn from_enrollment(
        endpoint: &str,
        kernel_id: PeerId,
        record: &super::config::EndpointRecord,
        file_roots: Vec<PathBuf>,
        client_certificate: Option<(&PathBuf, &PathBuf)>,
    ) -> Result<Self, EndpointHostError> {
        Self::from_enrollment_inner(
            endpoint,
            kernel_id,
            record,
            file_roots,
            client_certificate,
            true,
        )
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn from_enrollment_for_testing(
        endpoint: &str,
        kernel_id: PeerId,
        record: &super::config::EndpointRecord,
        file_roots: Vec<PathBuf>,
        client_certificate: Option<(&PathBuf, &PathBuf)>,
    ) -> Result<Self, EndpointHostError> {
        Self::from_enrollment_inner(
            endpoint,
            kernel_id,
            record,
            file_roots,
            client_certificate,
            false,
        )
    }

    fn from_enrollment_inner(
        endpoint: &str,
        kernel_id: PeerId,
        record: &super::config::EndpointRecord,
        file_roots: Vec<PathBuf>,
        client_certificate: Option<(&PathBuf, &PathBuf)>,
        production: bool,
    ) -> Result<Self, EndpointHostError> {
        let invalid = |message: String| EndpointHostError::Invalid(message);
        super::config::validate_id(endpoint).map_err(invalid)?;
        if production {
            record.validate(endpoint).map_err(invalid)?;
        } else {
            record.validate_structure(endpoint).map_err(invalid)?;
        }
        let endpoint_id = PeerId::new(endpoint)
            .map_err(|error| invalid(format!("endpoint id {endpoint:?}: {error}")))?;
        let link = match &record.link {
            super::config::LinkDirection::EndpointConnects(dial_in) => {
                let credential = match dial_in.credentials.as_ref() {
                    Some(Credentials::BearerToken(token)) => Credential::Bearer(token.clone()),
                    Some(Credentials::CertificateFingerprint(_)) => {
                        let Some((chain, key)) = client_certificate else {
                            return Err(invalid(
                                "certificate authentication needs the endpoint's client certificate"
                                    .to_owned(),
                            ));
                        };
                        let read = |path: &PathBuf| {
                            std::fs::read(path)
                                .map_err(|error| invalid(format!("{}: {error}", path.display())))
                        };
                        Credential::ClientCertificate {
                            chain_pem: read(chain)?,
                            key_pem: read(key)?,
                        }
                    }
                    None => {
                        return Err(invalid(
                            "a dialing endpoint needs credentials to present".to_owned(),
                        ));
                    }
                };
                let trust = match &dial_in.tls {
                    Some(tls) => {
                        let files = tls_trust_files(tls).map_err(invalid)?;
                        Trust {
                            system: files.system,
                            ca_pem: files.ca.into_iter().collect(),
                        }
                    }
                    None => Trust::default(),
                };
                let scheme = if dial_in.tls.is_some() { "wss" } else { "ws" };
                EndpointLink::Dial {
                    address: format!("{scheme}://{}/rutis", dial_in.listen),
                    credential,
                    trust,
                    reconnect: ReconnectConfig::default(),
                }
            }
            super::config::LinkDirection::KernelConnects(dial_out) => {
                let (bind, path) = split_dial_url(&dial_out.dial)?;
                let kernel_credential = match dial_out.credentials.as_ref() {
                    Some(Credentials::BearerToken(token)) => {
                        ListenCredential::Bearer(token.clone())
                    }
                    Some(Credentials::CertificateFingerprint(fingerprint)) => {
                        ListenCredential::CertificateFingerprint(normalize_fingerprint(fingerprint))
                    }
                    None => {
                        return Err(invalid(
                            "an endpoint listener needs the kernel's credential to admit"
                                .to_owned(),
                        ));
                    }
                };
                let tls = match &dial_out.tls {
                    Some(tls) => {
                        let (certificate_pem, key_pem) = tls_server_files(tls).map_err(invalid)?;
                        let client_ca_pem = tls_client_ca_file(tls).map_err(invalid)?;
                        Some(ServerTls {
                            certificate_pem,
                            key_pem,
                            client_ca_pem,
                        })
                    }
                    None => None,
                };
                EndpointLink::Listen {
                    bind,
                    path,
                    tls,
                    kernel_credential,
                }
            }
        };
        Ok(Self {
            endpoint_id,
            kernel_id,
            link,
            exports: EndpointExports::for_kernel_record(&record.exports, file_roots),
            home: None,
            #[cfg(feature = "testing")]
            test_hooks: HostTestHooks::default(),
        })
    }

    pub fn override_listen_bind(
        &mut self,
        bind: std::net::SocketAddr,
    ) -> Result<(), EndpointHostError> {
        match &mut self.link {
            EndpointLink::Listen { bind: target, .. } => {
                *target = bind.into();
                Ok(())
            }
            EndpointLink::Dial { .. } => Err(EndpointHostError::Invalid(
                "a listen bind override only applies to a kernelConnects enrollment".to_owned(),
            )),
        }
    }

    pub fn listen_path(&self) -> Option<&str> {
        match &self.link {
            EndpointLink::Listen { path, .. } => Some(path.as_str()),
            EndpointLink::Dial { .. } => None,
        }
    }
}

struct GenerationEntry {
    root: Option<Ctx>,
    closer: Arc<dyn rutis_bridge::channel::Closer>,
    established: bool,
}

struct GenerationState {
    live: Option<BTreeMap<u64, GenerationEntry>>,
    abort_handles: Vec<tokio::task::AbortHandle>,
}

struct GenerationTable {
    state: std::sync::Mutex<GenerationState>,
    tracker: tokio_util::task::TaskTracker,
    stop: tokio_util::sync::CancellationToken,
    #[cfg(feature = "testing")]
    counters: Arc<ListenerCounters>,
}

impl GenerationTable {
    fn new(
        stop: tokio_util::sync::CancellationToken,
        #[cfg(feature = "testing")] counters: Arc<ListenerCounters>,
    ) -> Self {
        Self {
            state: std::sync::Mutex::new(GenerationState {
                live: Some(BTreeMap::new()),
                abort_handles: Vec::new(),
            }),
            tracker: tokio_util::task::TaskTracker::new(),
            stop,
            #[cfg(feature = "testing")]
            counters,
        }
    }

    fn is_open(&self) -> bool {
        let state = self.state.lock().unwrap();
        !self.stop.is_cancelled() && state.live.is_some()
    }

    fn retire_locked(
        &self,
        abort_handles: &mut Vec<tokio::task::AbortHandle>,
        #[cfg(feature = "testing")] generation: u64,
        entry: GenerationEntry,
        reason: rutis_bridge::channel::Close,
        handle: &tokio::runtime::Handle,
    ) {
        entry.closer.close(reason);
        if let Some(root) = entry.root {
            #[cfg(feature = "testing")]
            let counters = self.counters.clone();
            let shutdown = self.tracker.spawn_on(
                async move {
                    shutdown_generation(&root).await;
                    #[cfg(feature = "testing")]
                    counters.record_shutdown(generation);
                },
                handle,
            );
            abort_handles.push(shutdown.abort_handle());
        }
    }

    fn insert(
        self: &Arc<Self>,
        generation: u64,
        channel: rutis_bridge::channel::Channel,
        config: Arc<EndpointHostConfig>,
        handle: &tokio::runtime::Handle,
    ) -> Result<(), rutis_bridge::channel::Channel> {
        let mut state = self.state.lock().unwrap();
        if self.stop.is_cancelled() || state.live.is_none() {
            return Err(channel);
        }
        let GenerationState {
            live,
            abort_handles,
        } = &mut *state;
        let table = live.as_mut().expect("checked open");
        abort_handles.retain(|task| !task.is_finished());
        let older: Vec<u64> = table
            .range(..generation)
            .filter(|(_, entry)| !entry.established)
            .map(|(key, _)| *key)
            .collect();
        for key in older {
            if let Some(entry) = table.remove(&key) {
                self.retire_locked(
                    abort_handles,
                    #[cfg(feature = "testing")]
                    key,
                    entry,
                    rutis_bridge::channel::Close::Replaced,
                    handle,
                );
            }
        }
        let closer = channel.closer.clone();
        table.insert(
            generation,
            GenerationEntry {
                root: None,
                closer,
                established: false,
            },
        );
        let root = Ctx::root_with(handle.clone());
        #[cfg(feature = "testing")]
        config
            .test_hooks
            .counters
            .roots_created
            .fetch_add(1, Ordering::SeqCst);
        if let Some(entry) = table.get_mut(&generation) {
            entry.root = Some(root.clone());
        }
        let task_table = Arc::clone(self);
        let task_handle = handle.clone();
        let stop = self.stop.clone();
        #[cfg(feature = "testing")]
        config
            .test_hooks
            .counters
            .tasks_spawned
            .fetch_add(1, Ordering::SeqCst);
        let spawned = self.tracker.spawn_on(
            async move {
                let outcome = tokio::select! {
                    biased;
                    _ = stop.cancelled() => None,
                    prepared = admission(&config, &root, channel) => Some(prepared),
                };
                match outcome {
                    Some(Ok(session)) => {
                        #[cfg(feature = "testing")]
                        let publish_hold = config.test_hooks.take_before_publish_hold(generation);
                        #[cfg(feature = "testing")]
                        if let Some(hold) = &publish_hold {
                            hold.wait().await;
                        }
                        match task_table.publish(generation, &task_handle) {
                            Ok(()) => {
                                #[cfg(feature = "testing")]
                                if let Some(hold) = publish_hold {
                                    hold.mark_completed();
                                }
                                tracing::info!(generation, "endpoint linked to its kernel");
                                tokio::select! {
                                    biased;
                                    _ = stop.cancelled() => {}
                                    _ = wait_session_end(session) => {}
                                }
                            }
                            Err(own) => {
                                if let Some(entry) = own {
                                    let reason = if stop.is_cancelled() {
                                        rutis_bridge::channel::Close::Done
                                    } else {
                                        rutis_bridge::channel::Close::Replaced
                                    };
                                    entry.closer.close(reason);
                                    if let Some(entry_root) = entry.root {
                                        shutdown_generation(&entry_root).await;
                                        #[cfg(feature = "testing")]
                                        task_table.counters.record_shutdown(generation);
                                    }
                                    #[cfg(feature = "testing")]
                                    if let Some(hold) = publish_hold {
                                        hold.mark_completed();
                                    }
                                    return;
                                }
                                #[cfg(feature = "testing")]
                                if let Some(hold) = publish_hold {
                                    hold.mark_completed();
                                }
                            }
                        }
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, "endpoint link setup failed");
                    }
                    None => {}
                }
                if let Some(entry) = task_table.remove(generation) {
                    entry.closer.close(rutis_bridge::channel::Close::Done);
                    if let Some(entry_root) = entry.root {
                        shutdown_generation(&entry_root).await;
                        #[cfg(feature = "testing")]
                        task_table.counters.record_shutdown(generation);
                    }
                }
            },
            handle,
        );
        abort_handles.push(spawned.abort_handle());
        Ok(())
    }

    fn publish(
        &self,
        generation: u64,
        handle: &tokio::runtime::Handle,
    ) -> Result<(), Option<GenerationEntry>> {
        let mut state = self.state.lock().unwrap();
        if self.stop.is_cancelled() {
            return Err(state
                .live
                .as_mut()
                .and_then(|table| table.remove(&generation)));
        }
        let GenerationState {
            live,
            abort_handles,
        } = &mut *state;
        let Some(table) = live.as_mut() else {
            return Err(None);
        };
        if table.keys().any(|key| *key > generation) {
            return Err(table.remove(&generation));
        }
        if !table.contains_key(&generation) {
            return Err(None);
        }
        let older: Vec<u64> = table.range(..generation).map(|(key, _)| *key).collect();
        for key in older {
            if let Some(entry) = table.remove(&key) {
                #[cfg(feature = "testing")]
                self.counters.record_replaced(key);
                self.retire_locked(
                    abort_handles,
                    #[cfg(feature = "testing")]
                    key,
                    entry,
                    rutis_bridge::channel::Close::Replaced,
                    handle,
                );
            }
        }
        if let Some(entry) = table.get_mut(&generation) {
            entry.established = true;
            #[cfg(feature = "testing")]
            self.counters.record_published(generation);
        }
        Ok(())
    }

    fn remove(&self, generation: u64) -> Option<GenerationEntry> {
        self.state
            .lock()
            .unwrap()
            .live
            .as_mut()
            .and_then(|table| table.remove(&generation))
    }

    fn drain(&self, handle: &tokio::runtime::Handle) -> Vec<tokio::task::AbortHandle> {
        let mut state = self.state.lock().unwrap();
        let GenerationState {
            live,
            abort_handles,
        } = &mut *state;
        if let Some(table) = live.take() {
            for (key, entry) in table {
                #[cfg(not(feature = "testing"))]
                let _ = key;
                self.retire_locked(
                    abort_handles,
                    #[cfg(feature = "testing")]
                    key,
                    entry,
                    rutis_bridge::channel::Close::Done,
                    handle,
                );
            }
        }
        self.tracker.close();
        std::mem::take(abort_handles)
    }
}

pub async fn run_endpoint_host(
    config: EndpointHostConfig,
    stop: tokio_util::sync::CancellationToken,
) -> Result<(), EndpointHostError> {
    let generation = Arc::new(AtomicU64::new(0));
    let config = Arc::new(config);
    match config.link.clone() {
        EndpointLink::Dial {
            address,
            credential,
            trust,
            reconnect,
        } => {
            dial_supervised(
                config, address, credential, trust, reconnect, generation, stop,
            )
            .await
        }
        EndpointLink::Listen {
            bind,
            path,
            tls,
            kernel_credential,
        } => listen_supervised(config, bind, path, tls, kernel_credential, generation, stop).await,
    }
}

async fn prepare_generation(
    config: &EndpointHostConfig,
    root: &Ctx,
    channel: rutis_bridge::channel::Channel,
) -> Result<rutis::host::FiberView, EndpointHostError> {
    let invalid = |message: String| EndpointHostError::Invalid(message);
    root.provide(super::LocalId(config.endpoint_id.clone()))
        .map_err(|error| invalid(format!("cannot provide the endpoint id: {error}")))?;
    if let Some(roots) = &config.exports.file_roots {
        let plugin = FileStoragePlugin::new(roots.clone());
        let storage = match roots.first() {
            Some(workspace) => root.plugin(plugin.workspace_boundary(
                dim_agent_capabilities::workspace_tools::FileToolBoundary {
                    workspace: workspace.clone(),
                    home: workspace.clone(),
                    write_roots: roots.clone(),
                    read_only_roots: Vec::new(),
                },
            )),
            None => root.plugin(plugin),
        };
        storage
            .running(Duration::from_secs(10))
            .await
            .map_err(|error| invalid(format!("fsHost cannot start: {error}")))?;
    }
    if config.exports.host_platform {
        let names = names();
        let document_home = config.home.clone();
        root.provide(ExecutionSettings::from_read(move |cancel| {
            let home = document_home.clone();
            Box::pin(async move {
                let read = tokio::task::spawn_blocking(move || {
                    let Some(home) = home else {
                        return Err("the endpoint has no user home for execution settings".to_owned());
                    };
                    let bytes = match std::fs::read(home.join("execution.json")) {
                        Ok(bytes) => bytes,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Ok(Switches::default());
                        }
                        Err(error) => {
                            return Err(format!(
                                "the endpoint cannot read its execution settings: {error}"
                            ));
                        }
                    };
                    serde_json::from_slice::<Switches>(&bytes).map_err(|error| {
                        format!("the endpoint execution settings are invalid: {error}")
                    })
                });
                tokio::select! {
                    outcome = read => match outcome {
                        Ok(Ok(switches)) => Ok(switches),
                        Ok(Err(message)) => Err(
                            dim_agent_capabilities::host::HostError::failed(message),
                        ),
                        Err(error) => Err(
                            dim_agent_capabilities::host::HostError::failed(error.to_string()),
                        ),
                    },
                    _ = cancel.cancelled() => Err(dim_agent_capabilities::host::HostError::Cancelled("execution settings read cancelled".into())),
                }
            })
        }))
        .map_err(|error| invalid(format!("cannot provide execution settings: {error}")))?;
        root.provide(ToolchainSourceHost::fixed(Vec::new()))
            .map_err(|error| invalid(format!("cannot provide toolchains: {error}")))?;
        let platform = root.plugin(
            HostPlatformPlugin::new(
                &names,
                HostPlatformConfig {
                    execution: names
                        .key()
                        .map_err(|error| invalid(format!("execution settings key: {error}")))?,
                    toolchain: names
                        .key()
                        .map_err(|error| invalid(format!("toolchain key: {error}")))?,
                    exec_shell_file: None,
                    home: None,
                },
            )
            .map_err(|error| invalid(format!("cannot configure hostPlatform: {error}")))?,
        );
        platform
            .running(Duration::from_secs(10))
            .await
            .map_err(|error| invalid(format!("hostPlatform cannot start: {error}")))?;
    }
    let greeted = Session::handshake(root, channel).await.map_err(|error| {
        EndpointHostError::Runtime(format!("session handshake failed: {error}"))
    })?;
    if greeted.id() != config.kernel_id.as_str() {
        return Err(EndpointHostError::Runtime(format!(
            "kernel id mismatch: the far end greeted as {:?}, not {:?}",
            greeted.id(),
            config.kernel_id.as_str()
        )));
    }
    let session = root.plugin(greeted);
    session
        .running(Duration::from_secs(10))
        .await
        .map_err(|error| {
            EndpointHostError::Runtime(format!("the kernel session cannot start: {error}"))
        })?;
    Ok(session)
}

fn names() -> dim_agent_runtime::Names<'static> {
    static SHARED: std::sync::OnceLock<(
        dim_agent_runtime::names::ServiceCatalog,
        rutis_loader::resolve::Build,
    )> = std::sync::OnceLock::new();
    let (catalog, build) = SHARED.get_or_init(|| {
        (
            dim_agent_capabilities::catalog(),
            rutis_loader::resolve::Build::default(),
        )
    });
    dim_agent_runtime::Names::copy(catalog, build)
}

async fn admission(
    config: &EndpointHostConfig,
    root: &Ctx,
    channel: rutis_bridge::channel::Channel,
) -> Result<rutis::host::FiberView, EndpointHostError> {
    match tokio::time::timeout(ADMISSION_TOTAL, prepare_generation(config, root, channel)).await {
        Ok(prepared) => prepared,
        Err(_) => Err(EndpointHostError::Runtime(format!(
            "admission did not complete within {}s",
            ADMISSION_TOTAL.as_secs()
        ))),
    }
}

async fn wait_session_end(session: rutis::host::FiberView) {
    let mut states = session.watch();
    loop {
        let state = states.borrow_and_update().state;
        if matches!(
            state,
            rutis::host::FiberState::Disposed | rutis::host::FiberState::Failed
        ) {
            break;
        }
        if states.changed().await.is_err() {
            break;
        }
    }
}

async fn dial_supervised(
    config: Arc<EndpointHostConfig>,
    address: String,
    credential: Credential,
    trust: Trust,
    reconnect: ReconnectConfig,
    generation: Arc<AtomicU64>,
    stop: tokio_util::sync::CancellationToken,
) -> Result<(), EndpointHostError> {
    let limits = Limits::default();
    let handle = tokio::runtime::Handle::current();
    let mut backoff = Backoff::new(&reconnect);
    loop {
        if stop.is_cancelled() {
            return Ok(());
        }
        let dial_url = super::config::normalize_dial_url(&address);
        let connecting = rutis_bridge::websocket::dial(
            dial_url.as_ref(),
            PROTOCOL,
            Some(&credential),
            &trust,
            &limits,
        );
        let dialed = tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            dialed = connecting => dialed,
        };
        let channel = match dialed {
            Ok(channel) => channel,
            Err(error) => {
                tracing::warn!(
                    error = log_safe(&error),
                    "endpoint cannot reach its kernel; retrying"
                );
                let delay = backoff.fail();
                tokio::select! {
                    _ = stop.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };
        let generation_id = generation.fetch_add(1, Ordering::SeqCst) + 1;
        let root = Ctx::root_with(handle.clone());
        let closer = channel.closer.clone();
        let mut building = std::pin::pin!(admission(&config, &root, channel));
        let prepared = tokio::select! {
            _ = stop.cancelled() => {
                closer.close(rutis_bridge::channel::Close::Done);
                shutdown_generation(&root).await;
                return Ok(());
            }
            prepared = &mut building => prepared,
        };
        match prepared {
            Ok(session) => {
                let linked = std::time::Instant::now();
                tracing::info!(generation = generation_id, "endpoint linked to its kernel");
                let stopping = tokio::select! {
                    _ = stop.cancelled() => true,
                    _ = wait_session_end(session) => false,
                };
                let lived = linked.elapsed();
                shutdown_generation(&root).await;
                if stopping {
                    return Ok(());
                }
                tracing::info!(generation = generation_id, "endpoint link dropped");
                let delay = if lived < backoff.base() {
                    backoff.fail()
                } else {
                    backoff.success()
                };
                tokio::select! {
                    _ = stop.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            Err(error) => {
                tracing::warn!(%error, "endpoint link setup failed; retrying");
                closer.close(rutis_bridge::channel::Close::Done);
                shutdown_generation(&root).await;
                let delay = backoff.fail();
                tokio::select! {
                    _ = stop.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

async fn listen_supervised(
    config: Arc<EndpointHostConfig>,
    bind: ListenBind,
    path: String,
    tls: Option<ServerTls>,
    kernel_credential: ListenCredential,
    generation: Arc<AtomicU64>,
    stop: tokio_util::sync::CancellationToken,
) -> Result<(), EndpointHostError> {
    let handle = tokio::runtime::Handle::current();
    let table = Arc::new(GenerationTable::new(
        stop.clone(),
        #[cfg(feature = "testing")]
        config.test_hooks.counters.clone(),
    ));
    let bind = bind.resolve()?;
    let listener_config = ListenerConfig {
        name: format!("endpoint {}", config.endpoint_id.as_str()),
        bind,
        path,
        tls,
    };
    let endpoint_config = config.clone();
    let endpoint_generation = generation.clone();
    let endpoint_handle = handle.clone();
    let endpoint_table = table.clone();
    let admit = Arc::new(move |upgrade: Upgrade<'_>| {
        if !endpoint_table.is_open() {
            return Err(Refused::Unavailable(
                "the endpoint host is stopping".to_owned(),
            ));
        }
        if !kernel_credential.matches(&upgrade) {
            return Err(Refused::Forbidden(
                "the credentials do not match the kernel".to_owned(),
            ));
        }
        let (config, generation, handle, table) = (
            endpoint_config.clone(),
            endpoint_generation.clone(),
            endpoint_handle.clone(),
            endpoint_table.clone(),
        );
        Ok(Admitted {
            protocol: PROTOCOL.to_owned(),
            deliver: Box::new(move |channel| {
                #[cfg(feature = "testing")]
                let deliver_hold = config.test_hooks.deliver_hold.lock().unwrap().take();
                #[cfg(feature = "testing")]
                if let Some(hold) = &deliver_hold {
                    hold.wait_blocking();
                }
                let generation_id = generation.fetch_add(1, Ordering::SeqCst) + 1;
                if let Err(channel) = table.insert(generation_id, channel, config, &handle) {
                    channel.closer.close(rutis_bridge::channel::Close::Done);
                }
                #[cfg(feature = "testing")]
                if let Some(hold) = deliver_hold {
                    hold.mark_completed();
                }
            }),
        })
    });
    let listener = listen(&listener_config, &Limits::default(), admit).map_err(|error| {
        EndpointHostError::Invalid(format!("endpoint listener {bind}: {error}"))
    })?;
    stop.cancelled().await;
    #[cfg(feature = "testing")]
    {
        let hold = config.test_hooks.before_drain_hold.lock().unwrap().take();
        if let Some(hold) = hold {
            hold.wait().await;
        }
    }
    drop(listener);
    let abort_handles = table.drain(&handle);
    if tokio::time::timeout(DRAIN_GRACE, table.tracker.wait())
        .await
        .is_err()
    {
        for task in abort_handles {
            task.abort();
        }
        tracing::warn!("endpoint generations did not settle within the drain grace");
    }
    Ok(())
}
