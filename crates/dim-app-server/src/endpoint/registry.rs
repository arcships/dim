use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use super::config::EndpointRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    NeverConnected,
    Connected,
    Disconnected,
}

impl ConnectionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NeverConnected => "never-connected",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("no endpoint named {0} is enrolled")]
    Unknown(String),
    #[error("endpoint {0} is not connected")]
    NotConnected(String),
    #[error("endpoint {endpoint} may not invoke kernel service {service}")]
    NotAllowed { endpoint: String, service: String },
    #[error("endpoint {endpoint} revoked: {reason}")]
    Revoked { endpoint: String, reason: String },
    #[error("endpoint {endpoint}: {reason}")]
    Unavailable { endpoint: String, reason: String },
}

pub(crate) struct ConnectionState {
    pub generation: u64,
    pub peer_root: rutis::Ctx,
    closer: Arc<dyn rutis_bridge::channel::Closer>,
}

impl ConnectionState {
    fn retire(self) -> Retired {
        self.closer.close(rutis_bridge::channel::Close::Replaced);
        Retired {
            peer_root: self.peer_root,
        }
    }
}

pub(crate) struct Retired {
    pub peer_root: rutis::Ctx,
}

#[cfg(feature = "testing")]
#[derive(Default)]
pub struct ExportWaitHold {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(feature = "testing")]
impl ExportWaitHold {
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    pub fn release(&self) {
        self.release.notify_one();
    }

    pub(crate) async fn wait(&self) {
        self.reached.notify_one();
        self.release.notified().await;
    }
}

struct EndpointState {
    record: EndpointRecord,
    live: Option<ConnectionState>,
    candidate: Option<ConnectionState>,
    ever_connected: bool,
    revoked: Option<String>,
    retire_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "testing")]
    export_wait_hold: Option<Arc<ExportWaitHold>>,
    #[cfg(feature = "testing")]
    export_deadline_dispose_hold: Option<Arc<ExportWaitHold>>,
}

pub(crate) struct Retirements {
    pub roots: Vec<rutis::Ctx>,
}

impl Retirements {
    fn new() -> Self {
        Self { roots: Vec::new() }
    }

    fn take(&mut self, retired: Retired) {
        self.roots.push(retired.peer_root);
    }

    fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }
}

pub struct EndpointRegistry {
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    endpoints: HashMap<String, EndpointState>,
    generation: u64,
}

#[derive(Debug, Clone)]
pub struct EndpointStatus {
    pub endpoint: String,
    pub status: ConnectionStatus,
    pub generation: Option<u64>,
    pub revoked: bool,
    pub exports: Vec<String>,
}

pub(crate) struct Registered {
    pub generation: u64,
    pub replaced: Retirements,
}

pub(crate) enum Published {
    NowLive(Retirements),
    NotCurrent,
}

impl EndpointRegistry {
    pub fn enroll(records: &super::config::EndpointsConfig) -> Arc<Self> {
        let endpoints = records
            .endpoints()
            .iter()
            .map(|(id, record)| {
                (
                    id.clone(),
                    EndpointState {
                        record: record.clone(),
                        live: None,
                        candidate: None,
                        ever_connected: false,
                        revoked: None,
                        retire_lock: Arc::new(tokio::sync::Mutex::new(())),
                        #[cfg(feature = "testing")]
                        export_wait_hold: None,
                        #[cfg(feature = "testing")]
                        export_deadline_dispose_hold: None,
                    },
                )
            })
            .collect();
        Arc::new(Self {
            state: Mutex::new(RegistryState {
                endpoints,
                generation: 0,
            }),
        })
    }

    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RegistryState::default()),
        })
    }

    pub fn enrolled(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .keys()
            .cloned()
            .collect()
    }

    pub fn record(&self, endpoint: &str) -> Option<EndpointRecord> {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .get(endpoint)
            .map(|state| state.record.clone())
    }

    pub fn statuses(&self) -> Vec<EndpointStatus> {
        let state = self.state.lock().unwrap();
        state
            .endpoints
            .iter()
            .map(|(id, endpoint)| EndpointStatus {
                endpoint: id.clone(),
                status: match (endpoint.live.is_some(), endpoint.ever_connected) {
                    (true, _) => ConnectionStatus::Connected,
                    (false, true) => ConnectionStatus::Disconnected,
                    (false, false) => ConnectionStatus::NeverConnected,
                },
                generation: endpoint.live.as_ref().map(|live| live.generation),
                revoked: endpoint.revoked.is_some(),
                exports: endpoint.record.exports.clone(),
            })
            .collect()
    }

    pub fn is_revoked(&self, endpoint: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .get(endpoint)
            .is_some_and(|state| state.revoked.is_some())
    }

    #[cfg(feature = "testing")]
    pub fn hold_next_export_wait(&self, endpoint: &str) -> Arc<ExportWaitHold> {
        let hold = Arc::new(ExportWaitHold::default());
        let mut state = self.state.lock().unwrap();
        if let Some(endpoint_state) = state.endpoints.get_mut(endpoint) {
            endpoint_state.export_wait_hold = Some(hold.clone());
        }
        hold
    }

    #[cfg(feature = "testing")]
    pub fn hold_next_export_deadline_dispose(&self, endpoint: &str) -> Arc<ExportWaitHold> {
        let hold = Arc::new(ExportWaitHold::default());
        let mut state = self.state.lock().unwrap();
        if let Some(endpoint_state) = state.endpoints.get_mut(endpoint) {
            endpoint_state.export_deadline_dispose_hold = Some(hold.clone());
        }
        hold
    }

    #[cfg(feature = "testing")]
    pub(crate) fn take_export_wait_hold(&self, endpoint: &str) -> Option<Arc<ExportWaitHold>> {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .get_mut(endpoint)
            .and_then(|endpoint_state| endpoint_state.export_wait_hold.take())
    }

    #[cfg(feature = "testing")]
    pub(crate) fn take_export_deadline_dispose_hold(
        &self,
        endpoint: &str,
    ) -> Option<Arc<ExportWaitHold>> {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .get_mut(endpoint)
            .and_then(|endpoint_state| endpoint_state.export_deadline_dispose_hold.take())
    }

    pub(crate) fn connect(
        &self,
        endpoint: &str,
        peer_root: rutis::Ctx,
        closer: Arc<dyn rutis_bridge::channel::Closer>,
        admission_open: impl FnOnce() -> bool,
    ) -> Result<Registered, EndpointError> {
        let mut state = self.state.lock().unwrap();
        if !admission_open() {
            return Err(EndpointError::Unavailable {
                endpoint: endpoint.to_owned(),
                reason: "the endpoint link is unloading".to_owned(),
            });
        }
        state.generation += 1;
        let generation = state.generation;
        let Some(endpoint_state) = state.endpoints.get_mut(endpoint) else {
            return Err(EndpointError::Unknown(endpoint.to_owned()));
        };
        if let Some(reason) = &endpoint_state.revoked {
            return Err(EndpointError::Revoked {
                endpoint: endpoint.to_owned(),
                reason: reason.clone(),
            });
        }
        let mut replaced = Retirements::new();
        if let Some(candidate) = endpoint_state.candidate.take() {
            replaced.take(candidate.retire());
        }
        endpoint_state.candidate = Some(ConnectionState {
            generation,
            peer_root,
            closer,
        });
        Ok(Registered {
            generation,
            replaced,
        })
    }

    pub(crate) fn publish(&self, endpoint: &str, generation: u64) -> Published {
        let mut state = self.state.lock().unwrap();
        let Some(endpoint_state) = state.endpoints.get_mut(endpoint) else {
            return Published::NotCurrent;
        };
        let is_current = endpoint_state
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.generation == generation);
        if !is_current {
            return Published::NotCurrent;
        }
        let candidate = endpoint_state.candidate.take().expect("checked current");
        let mut retired = Retirements::new();
        if let Some(live) = endpoint_state.live.take() {
            retired.take(live.retire());
        }
        endpoint_state.live = Some(candidate);
        endpoint_state.ever_connected = true;
        Published::NowLive(retired)
    }

    pub(crate) fn disconnect(&self, endpoint: &str, generation: u64) -> Retirements {
        let mut state = self.state.lock().unwrap();
        let mut retired = Retirements::new();
        let Some(endpoint_state) = state.endpoints.get_mut(endpoint) else {
            return retired;
        };
        if endpoint_state
            .live
            .as_ref()
            .is_some_and(|live| live.generation == generation)
        {
            retired.take(endpoint_state.live.take().expect("checked").retire());
        }
        if endpoint_state
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.generation == generation)
        {
            retired.take(endpoint_state.candidate.take().expect("checked").retire());
        }
        retired
    }

    pub(crate) fn live_peer_root(&self, endpoint: &str) -> Option<rutis::Ctx> {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .get(endpoint)
            .and_then(|state| state.live.as_ref())
            .map(|live| live.peer_root.clone())
    }

    pub async fn revoke(
        &self,
        endpoint: &str,
        reason: impl Into<String>,
    ) -> Result<bool, EndpointError> {
        let retire_lock = {
            let state = self.state.lock().unwrap();
            let Some(endpoint_state) = state.endpoints.get(endpoint) else {
                return Err(EndpointError::Unknown(endpoint.to_owned()));
            };
            endpoint_state.retire_lock.clone()
        };
        let _serialized = retire_lock.lock().await;
        let retired = {
            let mut state = self.state.lock().unwrap();
            let Some(endpoint_state) = state.endpoints.get_mut(endpoint) else {
                return Err(EndpointError::Unknown(endpoint.to_owned()));
            };
            endpoint_state.revoked = Some(reason.into());
            let mut retired = Retirements::new();
            if let Some(live) = endpoint_state.live.take() {
                retired.take(live.retire());
            }
            if let Some(candidate) = endpoint_state.candidate.take() {
                retired.take(candidate.retire());
            }
            retired
        };
        let cut = !retired.is_empty();
        for root in retired.roots {
            super::peer::shutdown_generation(&root).await;
        }
        Ok(cut)
    }

    pub(crate) fn retire_all(&self) -> Vec<rutis::Ctx> {
        let mut state = self.state.lock().unwrap();
        let mut roots = Vec::new();
        for endpoint in state.endpoints.values_mut() {
            if let Some(live) = endpoint.live.take() {
                roots.push(live.retire().peer_root);
            }
            if let Some(candidate) = endpoint.candidate.take() {
                roots.push(candidate.retire().peer_root);
            }
        }
        roots
    }

    pub fn export_allowed(&self, endpoint: &str, service: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .endpoints
            .get(endpoint)
            .is_some_and(|state| state.record.exports_allow(service))
    }

    pub async fn invoke<T>(
        &self,
        endpoint: &str,
        service: &str,
        method: &str,
        args: impl serde::Serialize,
    ) -> Result<T, EndpointError>
    where
        T: serde::de::DeserializeOwned + serde::Serialize,
    {
        {
            let state = self.state.lock().unwrap();
            let Some(endpoint_state) = state.endpoints.get(endpoint) else {
                return Err(EndpointError::Unknown(endpoint.to_owned()));
            };
            if let Some(reason) = &endpoint_state.revoked {
                return Err(EndpointError::Revoked {
                    endpoint: endpoint.to_owned(),
                    reason: reason.clone(),
                });
            }
        }
        if !self.export_allowed(endpoint, service) {
            return Err(EndpointError::NotAllowed {
                endpoint: endpoint.to_owned(),
                service: service.to_owned(),
            });
        }
        let Some(peer_root) = self.live_peer_root(endpoint) else {
            return Err(EndpointError::NotConnected(endpoint.to_owned()));
        };
        rutis_bridge::session::call_service(&peer_root, service, method, args)
            .await
            .map_err(|error| EndpointError::Unavailable {
                endpoint: endpoint.to_owned(),
                reason: error.to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::EndpointRecord;

    fn record(exports: &[&str]) -> EndpointRecord {
        EndpointRecord {
            exports: exports.iter().map(|entry| entry.to_string()).collect(),
            ..EndpointRecord::default()
        }
    }

    #[test]
    fn exact_and_wildcard_exports_match_exactly() {
        assert!(record(&["hostPlatform"]).exports_allow("hostPlatform"));
        assert!(!record(&["hostPlatform"]).exports_allow("hostPlat"));
        assert!(!record(&["hostPlatform"]).exports_allow("hostPlatformExtra"));
        assert!(record(&["*"]).exports_allow("hostPlatform"));
        assert!(record(&["*"]).exports_allow("anything"));
        assert!(!record(&[]).exports_allow("hostPlatform"));
    }
}
