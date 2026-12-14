use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use rutis::host::CtxHost;
use rutis::{Ctx, Plugin};
use rutis_bridge::channel::{ConnectError, PeerId};
use rutis_bridge::websocket::{
    Admitted, Credential, Limits, ListenerConfig, Refused, ServerTls, Trust, Upgrade, listen,
};

use super::admission::{Presented, log_safe};
use super::config::{
    Backoff, EndpointDialIn, EndpointsConfig, KernelDialOut, LinkDirection, normalize_dial_url,
    tls_client_ca_file, tls_server_files, tls_trust_files,
};
use super::peer::{SHUTDOWN_GRACE, ServeErrorKind, serve_connection, shutdown_generation};
use super::registry::EndpointRegistry;

const PROTOCOL: &str = "rutis.5";

pub struct EndpointLinkPlugin {
    kernel_id: PeerId,
    config: EndpointsConfig,
    registry: Arc<EndpointRegistry>,
}

impl EndpointLinkPlugin {
    pub fn new(kernel_id: PeerId, config: EndpointsConfig) -> (Self, Arc<EndpointRegistry>) {
        let registry = EndpointRegistry::enroll(&config);
        (
            Self {
                kernel_id,
                config,
                registry: registry.clone(),
            },
            registry,
        )
    }
}

impl Plugin for EndpointLinkPlugin {
    type Deps = ();

    fn name(&self) -> &str {
        "EndpointLink"
    }

    async fn apply(&self, ctx: &Ctx, (): Self::Deps) -> rutis::Result {
        ctx.provide(self.registry.clone()).map_err(|error| {
            rutis::Error::msg(format!("cannot provide the endpoint registry: {error}"))
        })?;
        let token = ctx.cancellation_token();
        {
            let registry = self.registry.clone();
            ctx.effect(move || async move {
                let roots = registry.retire_all();
                let shutdowns = roots.into_iter().map(|root| async move {
                    shutdown_generation(&root).await;
                });
                let all = futures_util::future::join_all(shutdowns);
                if tokio::time::timeout(SHUTDOWN_GRACE, all).await.is_err() {
                    tracing::warn!(
                        "endpoint peer roots did not finish shutting down within the grace"
                    );
                }
                Ok(())
            })?;
        }
        let mut listeners: BTreeMap<SocketAddr, Vec<(String, EndpointDialIn)>> = BTreeMap::new();
        for (id, record) in self.config.endpoints() {
            if let LinkDirection::EndpointConnects(listen_in) = &record.link {
                let bind = parse_bind(&listen_in.listen).map_err(rutis::Error::msg)?;
                listeners
                    .entry(bind)
                    .or_default()
                    .push((id.clone(), listen_in.clone()));
            }
        }
        for (bind, entries) in listeners {
            let tls = server_tls(&entries[0].1.tls, &bind)?;
            let admitted: Vec<(String, Option<super::config::Credentials>)> = entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.credentials.clone()))
                .collect();
            let admit = make_admission(
                self.registry.clone(),
                ctx.root_ctx(),
                self.kernel_id.clone(),
                ctx.handle().clone(),
                admitted,
                token.clone(),
            );
            let config = ListenerConfig {
                name: format!("endpoint-link {bind}"),
                bind,
                path: "/rutis".to_owned(),
                tls,
            };
            let listener = listen(&config, &Limits::default(), admit).map_err(|error| {
                rutis::Error::msg(format!("endpoint-link listener {bind}: {error}"))
            })?;
            let hold = listener;
            ctx.effect(move || async move {
                drop(hold);
                Ok(())
            })?;
        }
        for (id, record) in self.config.endpoints() {
            let LinkDirection::KernelConnects(dial_out) = &record.link else {
                continue;
            };
            let driver = DialDriver {
                endpoint: id.clone(),
                config: dial_out.clone(),
                kernel_root: ctx.root_ctx(),
                kernel_id: self.kernel_id.clone(),
                registry: self.registry.clone(),
                stop: token.clone(),
            };
            let stop = token.clone();
            let task = tokio::spawn(async move { driver.run().await });
            ctx.effect(move || async move {
                stop.cancel();
                task.abort();
                Ok(())
            })?;
        }
        Ok(())
    }
}

fn parse_bind(listen: &str) -> Result<SocketAddr, String> {
    listen.parse().map_err(|error| {
        format!("endpoint listen address {listen:?} is not a host:port socket address: {error}")
    })
}

fn server_tls(
    config: &Option<super::config::TlsConfig>,
    bind: &SocketAddr,
) -> Result<Option<ServerTls>, rutis::Error> {
    let Some(config) = config else {
        return Ok(None);
    };
    let invalid =
        |error: String| rutis::Error::msg(format!("endpoint-link listener {bind}: {error}"));
    let (certificate_pem, key_pem) = tls_server_files(config).map_err(invalid)?;
    let client_ca_pem = tls_client_ca_file(config).map_err(invalid)?;
    Ok(Some(ServerTls {
        certificate_pem,
        key_pem,
        client_ca_pem,
    }))
}

fn make_admission(
    registry: Arc<EndpointRegistry>,
    kernel_root: Ctx,
    kernel_id: PeerId,
    handle: tokio::runtime::Handle,
    entries: Vec<(String, Option<super::config::Credentials>)>,
    admission_open: tokio_util::sync::CancellationToken,
) -> rutis_bridge::websocket::Admit {
    Arc::new(move |upgrade: Upgrade<'_>| {
        let presented = Presented {
            bearer: upgrade.bearer.map(str::to_owned),
            certificate: upgrade.certificate.map(<[u8]>::to_vec),
        };
        let endpoint = entries.iter().find_map(|(id, expected)| {
            let matches = match expected {
                Some(expected) => presented.matches(expected),
                None => false,
            };
            (matches && !registry.is_revoked(id)).then(|| id.clone())
        });
        let Some(endpoint) = endpoint else {
            return Err(Refused::Forbidden(
                "the credentials do not match any enrolled endpoint".to_owned(),
            ));
        };
        let (kernel_root, kernel_id, registry, handle, admission_open) = (
            kernel_root.clone(),
            kernel_id.clone(),
            registry.clone(),
            handle.clone(),
            admission_open.clone(),
        );
        Ok(Admitted {
            protocol: PROTOCOL.to_owned(),
            deliver: Box::new(move |channel| {
                handle.spawn(async move {
                    match serve_connection(
                        kernel_root,
                        kernel_id,
                        endpoint.clone(),
                        registry,
                        channel,
                        admission_open,
                    )
                    .await
                    {
                        Ok(_session) => {
                            tracing::info!(endpoint, "endpoint connected")
                        }
                        Err(error) => match error.kind {
                            ServeErrorKind::Identity => tracing::warn!(
                                endpoint,
                                %error,
                                "endpoint connection refused: identity mismatch"
                            ),
                            _ => tracing::warn!(endpoint, %error, "endpoint connection failed"),
                        },
                    }
                });
            }),
        })
    })
}

struct DialDriver {
    endpoint: String,
    config: KernelDialOut,
    kernel_root: Ctx,
    kernel_id: PeerId,
    registry: Arc<EndpointRegistry>,
    stop: tokio_util::sync::CancellationToken,
}

impl DialDriver {
    async fn run(self) {
        let mut backoff = Backoff::new(&self.config.reconnect);
        let limits = Limits::default();
        loop {
            if self.stop.is_cancelled() || self.registry.is_revoked(&self.endpoint) {
                return;
            }
            let attempt = self.dial_once(&limits).await;
            let delay = match attempt {
                Ok(session) => {
                    let linked = std::time::Instant::now();
                    let mut states = session.watch();
                    loop {
                        let state = states.borrow_and_update().state;
                        if matches!(
                            state,
                            rutis::host::FiberState::Disposed | rutis::host::FiberState::Failed
                        ) {
                            break;
                        }
                        tokio::select! {
                            _ = self.stop.cancelled() => return,
                            changed = states.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    if self.stop.is_cancelled() {
                        return;
                    }
                    tracing::info!(endpoint = self.endpoint, "endpoint connection dropped");
                    if linked.elapsed() < backoff.base() {
                        backoff.fail()
                    } else {
                        backoff.success()
                    }
                }
                Err(DialFailure::Connect(error)) => {
                    tracing::warn!(
                        endpoint = self.endpoint,
                        error = log_safe(&error),
                        "endpoint dial failed; retrying"
                    );
                    backoff.fail()
                }
                Err(DialFailure::Serve(error)) => {
                    tracing::warn!(
                        endpoint = self.endpoint,
                        %error,
                        "endpoint connection failed; retrying"
                    );
                    backoff.fail()
                }
            };
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    async fn dial_once(&self, limits: &Limits) -> Result<rutis::host::FiberView, DialFailure> {
        let trust = self.trust()?;
        let credential = self.credential()?;
        let dial_url = normalize_dial_url(&self.config.dial);
        let channel = rutis_bridge::websocket::dial(
            dial_url.as_ref(),
            PROTOCOL,
            credential.as_ref(),
            &trust,
            limits,
        )
        .await
        .map_err(DialFailure::Connect)?;
        serve_connection(
            self.kernel_root.clone(),
            self.kernel_id.clone(),
            self.endpoint.clone(),
            self.registry.clone(),
            channel,
            self.stop.clone(),
        )
        .await
        .map_err(|error| DialFailure::Serve(error.to_string()))
    }

    fn trust(&self) -> Result<Trust, DialFailure> {
        let Some(config) = &self.config.tls else {
            return Ok(Trust::default());
        };
        let files = tls_trust_files(config)
            .map_err(|error| DialFailure::Connect(ConnectError::Incompatible { reason: error }))?;
        let ca_pem = files.ca.into_iter().collect();
        Ok(Trust {
            system: files.system,
            ca_pem,
        })
    }

    fn credential(&self) -> Result<Option<Credential>, DialFailure> {
        match self.config.credentials.as_ref() {
            None => Err(DialFailure::Connect(ConnectError::Incompatible {
                reason: format!(
                    "endpoint {}: enrollments need credentials to present",
                    self.endpoint
                ),
            })),
            Some(super::config::Credentials::BearerToken(token)) => {
                Ok(Some(Credential::Bearer(token.clone())))
            }
            Some(super::config::Credentials::CertificateFingerprint(_)) => {
                let read = |path: &std::path::PathBuf| {
                    std::fs::read(path)
                        .map_err(|error| format!("{}: {error}", path.display()))
                        .map_err(|reason| {
                            DialFailure::Connect(ConnectError::Incompatible { reason })
                        })
                };
                let (Some(chain), Some(key)) =
                    (&self.config.client_certificate, &self.config.client_key)
                else {
                    return Err(DialFailure::Connect(ConnectError::Incompatible {
                        reason: format!(
                            "endpoint {}: certificate-fingerprint admission needs clientCertificate and clientKey",
                            self.endpoint
                        ),
                    }));
                };
                Ok(Some(Credential::ClientCertificate {
                    chain_pem: read(chain)?,
                    key_pem: read(key)?,
                }))
            }
        }
    }
}

enum DialFailure {
    Connect(ConnectError),
    Serve(String),
}
