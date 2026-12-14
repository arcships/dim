use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum EndpointConfigError {
    #[error("endpoint-link configuration is invalid: {0}")]
    Invalid(String),
    #[error("endpoint-link configuration file cannot be read: {0}")]
    Read(String),
}

impl EndpointConfigError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EndpointsConfig {
    #[serde(flatten)]
    endpoints: BTreeMap<String, EndpointRecord>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct EndpointsConfigWire {
    #[serde(flatten)]
    endpoints: BTreeMap<String, EndpointRecord>,
}

impl TryFrom<EndpointsConfigWire> for EndpointsConfig {
    type Error = EndpointConfigError;

    fn try_from(wire: EndpointsConfigWire) -> Result<Self, Self::Error> {
        Self::new(wire.endpoints)
    }
}

impl<'de> Deserialize<'de> for EndpointsConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        EndpointsConfig::try_from(EndpointsConfigWire::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl EndpointsConfig {
    pub fn new(endpoints: BTreeMap<String, EndpointRecord>) -> Result<Self, EndpointConfigError> {
        let config = Self { endpoints };
        config.validate(true)?;
        Ok(config)
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn new_for_testing(
        endpoints: BTreeMap<String, EndpointRecord>,
    ) -> Result<Self, EndpointConfigError> {
        let config = Self { endpoints };
        config.validate(false)?;
        Ok(config)
    }

    pub(crate) fn endpoints(&self) -> &BTreeMap<String, EndpointRecord> {
        &self.endpoints
    }

    pub fn parse(text: &str) -> Result<Self, EndpointConfigError> {
        let wire: EndpointsConfigWire = serde_json::from_str(text)
            .map_err(|error| invalid(format!("invalid JSON: {error}")))?;
        wire.try_into()
    }

    pub fn load(path: &Path) -> Result<Self, EndpointConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| EndpointConfigError::Read(format!("{}: {error}", path.display())))?;
        Self::parse(&text)
    }

    fn validate(&self, production: bool) -> Result<(), EndpointConfigError> {
        let mut bearer_holders: BTreeMap<String, String> = BTreeMap::new();
        let mut fingerprint_holders: BTreeMap<String, String> = BTreeMap::new();
        let mut listeners: BTreeMap<std::net::SocketAddr, (String, Option<TlsConfig>)> =
            BTreeMap::new();
        for (id, record) in &self.endpoints {
            validate_id(id).map_err(invalid)?;
            if production {
                record.validate(id).map_err(invalid)?;
            } else {
                record.validate_structure(id).map_err(invalid)?;
            }
            if let Some(bearer) = record.bearer_token()
                && let Some(other) = bearer_holders.insert(bearer.as_str().to_owned(), id.clone())
            {
                return Err(invalid(format!(
                    "endpoints {other} and {id} share a bearer token: credentials must identify one endpoint"
                )));
            }
            if let Some(fingerprint) = record.certificate_fingerprint()
                && let Some(other) = fingerprint_holders.insert(fingerprint, id.clone())
            {
                return Err(invalid(format!(
                    "endpoints {other} and {id} pin the same certificate fingerprint: credentials must identify one endpoint"
                )));
            }
            if let LinkDirection::EndpointConnects(dial_in) = &record.link
                && let Ok(bind) = dial_in.listen.parse::<std::net::SocketAddr>()
            {
                match listeners.get(&bind) {
                    Some((other, tls)) if *tls != dial_in.tls => {
                        return Err(invalid(format!(
                            "endpoints {other} and {id} listen on {bind} with different TLS configurations: one listener has one TLS configuration"
                        )));
                    }
                    Some(_) => {}
                    None => {
                        listeners.insert(bind, (id.clone(), dial_in.tls.clone()));
                    }
                }
            }
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> EndpointConfigError {
    EndpointConfigError::invalid(message)
}

pub const EXPORTABLE_CAPACITIES: &[&str] = &["fsHost", "hostPlatform"];

pub(crate) fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("endpoint id is empty".to_owned());
    }
    if id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        Ok(())
    } else {
        Err(format!(
            "endpoint id {id:?} is invalid: lowercase letters, digits and '-' only"
        ))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EndpointRecord {
    pub link: LinkDirection,
    #[serde(default)]
    pub exports: Vec<String>,
}

impl EndpointRecord {
    pub(crate) fn validate(&self, id: &str) -> Result<(), String> {
        self.validate_structure(id)?;
        match &self.link {
            LinkDirection::KernelConnects(kernel) => {
                if !kernel.dial.starts_with("wss://") {
                    return Err(format!(
                        "endpoint {id}: kernelConnects enrollments need a wss:// dial address: production links are always encrypted"
                    ));
                }
            }
            LinkDirection::EndpointConnects(endpoint) => {
                if endpoint.tls.is_none() {
                    return Err(format!(
                        "endpoint {id}: endpointConnects enrollments need a tls configuration: production links are always encrypted"
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_structure(&self, id: &str) -> Result<(), String> {
        self.link.validate(id)?;
        let credentials = match &self.link {
            LinkDirection::KernelConnects(kernel) => &kernel.credentials,
            LinkDirection::EndpointConnects(endpoint) => &endpoint.credentials,
        };
        if credentials.is_none() {
            return Err(format!(
                "endpoint {id}: enrollments need credentials so the far end can be admitted"
            ));
        }
        for name in &self.exports {
            if !EXPORTABLE_CAPACITIES.contains(&name.as_str()) && !matches!(name.as_str(), "*") {
                return Err(format!(
                    "endpoint {id} exports {name:?}: not an exportable capacity ({}, or `*`)",
                    EXPORTABLE_CAPACITIES.join(", ")
                ));
            }
        }
        Ok(())
    }

    fn bearer_token(&self) -> Option<Bearer> {
        match &self.link {
            LinkDirection::KernelConnects(kernel) => {
                kernel.credentials.as_ref().and_then(Credentials::bearer)
            }
            LinkDirection::EndpointConnects(endpoint) => {
                endpoint.credentials.as_ref().and_then(Credentials::bearer)
            }
        }
    }

    fn certificate_fingerprint(&self) -> Option<String> {
        let credentials = match &self.link {
            LinkDirection::KernelConnects(kernel) => kernel.credentials.as_ref(),
            LinkDirection::EndpointConnects(endpoint) => endpoint.credentials.as_ref(),
        }?;
        match credentials {
            Credentials::CertificateFingerprint(fingerprint) => {
                Some(normalize_fingerprint(fingerprint))
            }
            Credentials::BearerToken(_) => None,
        }
    }

    pub(crate) fn exports_allow(&self, service: &str) -> bool {
        self.exports
            .iter()
            .any(|pattern| pattern == "*" || pattern == service)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkDirection {
    EndpointConnects(EndpointDialIn),
    KernelConnects(KernelDialOut),
}

impl Default for LinkDirection {
    fn default() -> Self {
        Self::EndpointConnects(EndpointDialIn::default())
    }
}

impl LinkDirection {
    fn validate(&self, id: &str) -> Result<(), String> {
        match self {
            Self::EndpointConnects(config) => config.validate(id),
            Self::KernelConnects(config) => config.validate(id),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EndpointDialIn {
    pub listen: String,
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    #[serde(default)]
    pub credentials: Option<Credentials>,
}

impl EndpointDialIn {
    fn validate(&self, id: &str) -> Result<(), String> {
        if self.listen.is_empty() {
            return Err(format!("endpoint {id}: listen address is empty"));
        }
        if self.listen.parse::<std::net::SocketAddr>().is_err() {
            return Err(format!(
                "endpoint {id}: listen address {:?} is not a host:port socket address",
                self.listen
            ));
        }
        if let Some(credentials) = &self.credentials {
            credentials.validate(id)?;
            if matches!(credentials, Credentials::CertificateFingerprint(_))
                && self.tls.as_ref().and_then(|tls| tls.ca.as_ref()).is_none()
            {
                return Err(format!(
                    "endpoint {id}: certificate-fingerprint admission needs tls.ca to verify the endpoint's client certificate"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KernelDialOut {
    pub dial: String,
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    #[serde(default)]
    pub credentials: Option<Credentials>,
    #[serde(default)]
    pub client_certificate: Option<PathBuf>,
    #[serde(default)]
    pub client_key: Option<PathBuf>,
    #[serde(default)]
    pub reconnect: ReconnectConfig,
}

impl KernelDialOut {
    fn validate(&self, id: &str) -> Result<(), String> {
        if self.dial.is_empty() {
            return Err(format!("endpoint {id}: dial address is empty"));
        }
        if !self.dial.starts_with("ws://") && !self.dial.starts_with("wss://") {
            return Err(format!(
                "endpoint {id}: dial address {:?} is not a ws:// or wss:// address",
                self.dial
            ));
        }
        if let Some(credentials) = &self.credentials {
            credentials.validate(id)?;
            if matches!(credentials, Credentials::CertificateFingerprint(_))
                && self.tls.as_ref().and_then(|tls| tls.ca.as_ref()).is_none()
            {
                return Err(format!(
                    "endpoint {id}: certificate-fingerprint admission needs tls.ca so the endpoint can verify the kernel's client certificate"
                ));
            }
        }
        if self.dial.starts_with("wss://")
            && (self.tls.is_none()
                || self
                    .tls
                    .as_ref()
                    .is_some_and(|tls| tls.certificate.is_none() || tls.private_key.is_none()))
        {
            return Err(format!(
                "endpoint {id}: a wss:// dial address means the endpoint's listener presents tls.certificate and tls.privateKey"
            ));
        }
        if self.dial.starts_with("ws://") && self.tls.is_some() {
            return Err(format!(
                "endpoint {id}: a ws:// dial address cannot carry tls configuration"
            ));
        }
        match (&self.client_certificate, &self.client_key) {
            (Some(_), Some(_)) => {}
            (None, None) => {
                if matches!(
                    self.credentials,
                    Some(Credentials::CertificateFingerprint(_))
                ) {
                    return Err(format!(
                        "endpoint {id}: certificate-fingerprint admission needs the kernel's clientCertificate and clientKey"
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "endpoint {id}: clientCertificate and clientKey come together"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TlsConfig {
    pub certificate: Option<PathBuf>,
    pub private_key: Option<PathBuf>,
    pub ca: Option<PathBuf>,
    pub system_roots: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Credentials {
    BearerToken(String),
    CertificateFingerprint(String),
}

impl Credentials {
    fn validate(&self, id: &str) -> Result<(), String> {
        match self {
            Self::BearerToken(token) => {
                if token.len() < 16 {
                    return Err(format!(
                        "endpoint {id}: bearer token is shorter than 16 characters"
                    ));
                }
            }
            Self::CertificateFingerprint(fingerprint) => {
                let hex = normalize_fingerprint(fingerprint);
                if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(format!(
                        "endpoint {id}: certificate fingerprint {fingerprint:?} is not 64 hex digits"
                    ));
                }
            }
        }
        Ok(())
    }

    fn bearer(&self) -> Option<Bearer> {
        match self {
            Self::BearerToken(token) => Some(Bearer(token.clone())),
            Self::CertificateFingerprint(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Backoff {
    base: std::time::Duration,
    max: std::time::Duration,
    delay: std::time::Duration,
}

impl Backoff {
    pub(crate) fn new(config: &ReconnectConfig) -> Self {
        let base = config.base();
        Self {
            base,
            max: config.max().max(base),
            delay: base,
        }
    }

    pub(crate) fn fail(&mut self) -> std::time::Duration {
        let delay = self.delay;
        self.delay = (self.delay * 2).min(self.max);
        delay
    }

    pub(crate) fn success(&mut self) -> std::time::Duration {
        self.delay = self.base;
        self.base
    }

    pub(crate) fn base(&self) -> std::time::Duration {
        self.base
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconnectConfig {
    pub base_ms: Option<u64>,
    pub max_ms: Option<u64>,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            base_ms: Some(1_000),
            max_ms: Some(30_000),
        }
    }
}

impl ReconnectConfig {
    pub fn base(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.base_ms.unwrap_or(1_000))
    }

    pub fn max(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.max_ms.unwrap_or(30_000))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Bearer(String);

impl Bearer {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) fn normalize_dial_url(dial: &str) -> std::borrow::Cow<'_, str> {
    let Some(scheme_len) = dial
        .starts_with("wss://")
        .then_some(6)
        .or_else(|| dial.starts_with("ws://").then_some(5))
    else {
        return std::borrow::Cow::Borrowed(dial);
    };
    let rest = &dial[scheme_len..];
    let Some(query_at) = rest.find('?') else {
        return std::borrow::Cow::Borrowed(dial);
    };
    if rest[..query_at].contains('/') {
        return std::borrow::Cow::Borrowed(dial);
    }
    let split = scheme_len + query_at;
    let mut normalized = String::with_capacity(dial.len() + 1);
    normalized.push_str(&dial[..split]);
    normalized.push('/');
    normalized.push_str(&dial[split..]);
    std::borrow::Cow::Owned(normalized)
}

pub(crate) fn normalize_fingerprint(fingerprint: &str) -> String {
    fingerprint
        .strip_prefix("sha256:")
        .unwrap_or(fingerprint)
        .replace(':', "")
        .to_ascii_lowercase()
}

fn read_pem(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))
}

pub(crate) fn tls_server_files(config: &TlsConfig) -> Result<(Vec<u8>, Vec<u8>), String> {
    let certificate = config
        .certificate
        .as_ref()
        .ok_or_else(|| "TLS needs a certificate".to_owned())
        .and_then(|path| read_pem(path))?;
    let key = config
        .private_key
        .as_ref()
        .ok_or_else(|| "TLS needs a private key".to_owned())
        .and_then(|path| read_pem(path))?;
    Ok((certificate, key))
}

pub(crate) fn tls_client_ca_file(config: &TlsConfig) -> Result<Option<Vec<u8>>, String> {
    config.ca.as_ref().map(|path| read_pem(path)).transpose()
}

pub(crate) struct TlsTrustFiles {
    pub ca: Option<Vec<u8>>,
    pub system: bool,
}

pub(crate) fn tls_trust_files(config: &TlsConfig) -> Result<TlsTrustFiles, String> {
    Ok(TlsTrustFiles {
        ca: config.ca.as_ref().map(|path| read_pem(path)).transpose()?,
        system: config.system_roots.unwrap_or(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_escalates_caps_and_resets() {
        let config = ReconnectConfig {
            base_ms: Some(100),
            max_ms: Some(450),
        };
        let mut backoff = Backoff::new(&config);
        assert_eq!(backoff.fail(), std::time::Duration::from_millis(100));
        assert_eq!(backoff.fail(), std::time::Duration::from_millis(200));
        assert_eq!(backoff.fail(), std::time::Duration::from_millis(400));
        assert_eq!(backoff.fail(), std::time::Duration::from_millis(450));
        assert_eq!(backoff.fail(), std::time::Duration::from_millis(450));
        backoff.success();
        assert_eq!(backoff.fail(), std::time::Duration::from_millis(100));
        backoff.success();
        assert_eq!(backoff.base(), std::time::Duration::from_millis(100));
    }

    #[test]
    fn load_reads_and_validates_an_enrollment_document() {
        let path = std::env::temp_dir().join(format!(
            "dm-endpoints-config-test-{}.json",
            std::process::id()
        ));
        let document = serde_json::json!({
            "endpoint-a": {
                "link": {
                    "endpointConnects": {
                        "listen": "127.0.0.1:9443",
                        "tls": {
                            "certificate": "server.pem",
                            "privateKey": "server-key.pem"
                        },
                        "credentials": { "bearerToken": "a-long-enough-token" }
                    }
                }
            }
        });
        std::fs::write(&path, serde_json::to_string(&document).unwrap()).unwrap();
        let loaded = EndpointsConfig::load(&path);
        let _ = std::fs::remove_file(&path);
        loaded.unwrap_or_else(|error| panic!("a valid document must load: {error}"));
        assert!(
            EndpointsConfig::load(&path).is_err(),
            "a missing file must surface as a read error"
        );

        let document = serde_json::json!({
            "endpoint-a": {
                "link": {
                    "kernelConnects": {
                        "dial": "ws://127.0.0.1:9443/rutis",
                        "credentials": { "bearerToken": "a-long-enough-token" }
                    }
                }
            }
        });
        std::fs::write(&path, serde_json::to_string(&document).unwrap()).unwrap();
        let error = EndpointsConfig::load(&path)
            .err()
            .unwrap_or_else(|| panic!("a plaintext enrollment must be refused"));
        let _ = std::fs::remove_file(&path);
        assert!(
            error
                .to_string()
                .contains("production links are always encrypted"),
            "load must surface validation errors: {error}"
        );
    }

    #[test]
    fn validation_rejects_duplicate_fingerprints() {
        let fingerprint = Credentials::CertificateFingerprint("a".repeat(64));
        let endpoints = ["endpoint-a", "endpoint-b"]
            .into_iter()
            .map(|id| {
                (
                    id.to_owned(),
                    EndpointRecord {
                        link: LinkDirection::EndpointConnects(EndpointDialIn {
                            listen: "127.0.0.1:9443".to_owned(),
                            tls: None,
                            credentials: Some(fingerprint.clone()),
                        }),
                        exports: Vec::new(),
                    },
                )
            })
            .collect();
        assert!(EndpointsConfig::new(endpoints).is_err());
    }
}
