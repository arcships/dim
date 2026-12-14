use std::net::SocketAddr;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dim_app_server::endpoint::config::{
    Credentials, EndpointConfigError, EndpointDialIn, EndpointRecord, EndpointsConfig,
    LinkDirection,
};

use dim_app_server::endpoint::registry::EndpointRegistry;
use dim_app_server::endpoint::{ConnectionStatus, EndpointLinkPlugin};
use rutis::Ctx;
use rutis::host::CtxHost;
use rutis_bridge::channel::PeerId;
use serde_json::{Value, json};

const KERNEL_ID: &str = "dim-test-kernel";
const TIMEOUT: Duration = Duration::from_secs(20);

fn tracing_log() -> Arc<Mutex<Vec<u8>>> {
    use std::sync::OnceLock;
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOG.get_or_init(|| {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        struct MakeCapture(Arc<Mutex<Vec<u8>>>);
        impl tracing_subscriber::fmt::MakeWriter<'_> for MakeCapture {
            type Writer = Capture;
            fn make_writer(&self) -> Self::Writer {
                Capture(self.0.clone())
            }
        }
        tracing_subscriber::fmt()
            .with_writer(MakeCapture(buffer.clone()))
            .with_ansi(false)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "dim_app_server::endpoint=debug".parse().unwrap()),
            )
            .try_init()
            .ok();
        buffer
    })
    .clone()
}

fn captured_log() -> String {
    let buffer = tracing_log();
    String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned()
}

fn pick_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn token(tag: &str) -> String {
    format!("test-token-{tag}-{}", uuid::Uuid::new_v4().simple())
}

fn record_dial_in(listen: SocketAddr, bearer: &str, exports: &[&str]) -> EndpointRecord {
    EndpointRecord {
        link: LinkDirection::EndpointConnects(EndpointDialIn {
            listen: listen.to_string(),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.to_owned())),
        }),
        exports: exports.iter().map(|name| name.to_string()).collect(),
    }
}

fn config_for(records: Vec<(impl Into<String>, EndpointRecord)>) -> EndpointsConfig {
    EndpointsConfig::new_for_testing(
        records
            .into_iter()
            .map(|(id, record)| (id.into(), record))
            .collect(),
    )
    .unwrap()
}

struct Kernel {
    root: Ctx,
    registry: Arc<EndpointRegistry>,
    view: rutis::host::FiberView,
}

async fn mount_kernel(config: EndpointsConfig) -> Kernel {
    let root = Ctx::root().unwrap();
    let kernel_id = PeerId::new(KERNEL_ID).unwrap();
    let (plugin, registry) = EndpointLinkPlugin::new(kernel_id, config);
    let view = root.plugin(plugin);
    view.running(Duration::from_secs(10))
        .await
        .unwrap_or_else(|error| panic!("endpoint-link plugin cannot start: {error}"));
    Kernel {
        root,
        registry,
        view,
    }
}

async fn wait_connected(registry: &EndpointRegistry, endpoint: &str) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let connected = registry.statuses().iter().any(|status| {
                status.endpoint == endpoint && status.status == ConnectionStatus::Connected
            });
            if connected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let captured = captured_log();
        let tail = &captured[captured.len().saturating_sub(3000)..];
        panic!("endpoint {endpoint} did not connect in time; recent log:\n{tail}")
    });
}

async fn wait_disconnected(registry: &EndpointRegistry, endpoint: &str) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let disconnected = registry.statuses().iter().any(|status| {
                status.endpoint == endpoint && status.status != ConnectionStatus::Connected
            });
            if disconnected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("endpoint {endpoint} did not disconnect in time"));
}

impl Kernel {
    async fn shutdown(self) {
        drop(self.view);
        self.root.shutdown().await.ok();
    }
}

#[tokio::test]
async fn endpoint_cannot_enumerate_or_call_unlisted_kernel_services() {
    let port = pick_port();
    let bearer = token("probe");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost"]);
    let config = config_for(vec![("endpoint-probe", record.clone())]);
    let kernel = mount_kernel(config).await;

    mount_probes(&kernel.root, &["workspaceProbe", "secretService"]).await;
    let control = control_session(&kernel).await;
    for name in ["workspaceProbe", "secretService"] {
        wait_imported(&control, name).await;
        let reply: Result<Value, _> =
            rutis_bridge::session::call_service(&control, name, "ping", ()).await;
        assert!(
            reply.is_ok(),
            "{name} does not cross an open kernel-to-kernel session: {reply:?}"
        );
    }

    let probe_root = Ctx::root().unwrap();
    probe_root
        .provide(rutis_bridge::LocalId(
            PeerId::new("endpoint-probe").unwrap(),
        ))
        .unwrap();
    mount_probes(&probe_root, &["fsHost"]).await;
    let channel = rutis_bridge::websocket::dial(
        &format!("ws://127.0.0.1:{port}/rutis"),
        "rutis.5",
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
        &rutis_bridge::websocket::Trust::default(),
        &rutis_bridge::websocket::Limits::default(),
    )
    .await
    .unwrap();
    let greeted = rutis_bridge::Session::handshake(&probe_root, channel)
        .await
        .unwrap();
    let _session = probe_root.plugin(greeted);
    wait_connected(&kernel.registry, "endpoint-probe").await;

    let served: Result<Value, _> = kernel
        .registry
        .invoke("endpoint-probe", "fsHost", "ping", json!([]))
        .await;
    assert!(
        served.is_ok(),
        "the endpoint's announced fsHost never served the kernel: {served:?}"
    );

    let visible = |name: &str| {
        probe_root
            .get_at::<dyn rutis_bridge::session::HostDispatch>(&rutis_bridge::session::host_key(
                name,
            ))
            .is_some()
    };
    for name in ["workspaceProbe", "secretService"] {
        assert!(!visible(name), "{name} must not be visible to the endpoint");
        let reply: Result<Value, _> =
            rutis_bridge::session::call_service(&probe_root, name, "ping", ()).await;
        assert!(
            reply.is_err(),
            "{name} must not be callable from the endpoint: {reply:?}"
        );
    }

    mount_probes(&kernel.root, &["lateService"]).await;
    wait_imported(&control, "lateService").await;
    let served: Result<Value, _> = kernel
        .registry
        .invoke("endpoint-probe", "fsHost", "ping", json!([]))
        .await;
    assert!(
        served.is_ok(),
        "the endpoint's announced fsHost stopped serving: {served:?}"
    );
    assert!(
        !visible("lateService"),
        "a kernel service provided after the endpoint connected is visible"
    );
    let late: Result<Value, _> =
        rutis_bridge::session::call_service(&probe_root, "lateService", "ping", ()).await;
    assert!(
        late.is_err(),
        "a kernel service provided after the endpoint connected answered: {late:?}"
    );

    kernel
        .registry
        .revoke("endpoint-probe", "enrollment withdrawn")
        .await
        .unwrap();
    wait_disconnected(&kernel.registry, "endpoint-probe").await;

    probe_root.shutdown().await.ok();
    control.shutdown().await.ok();
    kernel.shutdown().await;
}

struct ProbeService;

impl rutis_bridge::session::HostDispatch for ProbeService {
    fn invoke(
        &self,
        method: &str,
        _args: rutis_bridge::session::Value,
    ) -> rutis_bridge::session::Reply {
        assert_eq!(method, "ping");
        Ok(rutis_bridge::session::Value::Data(json!("pong")))
    }
    fn methods(&self) -> Option<Value> {
        Some(json!({ "ping": "sync" }))
    }
}

struct ProbePlugin {
    names: Vec<&'static str>,
}

impl rutis::Plugin for ProbePlugin {
    type Deps = ();

    async fn apply(&self, ctx: &Ctx, _deps: Self::Deps) -> Result<(), rutis::Error> {
        for name in &self.names {
            ctx.provide_at(
                rutis_bridge::session::host_key(name),
                Arc::new(ProbeService) as Arc<dyn rutis_bridge::session::HostDispatch>,
            )?;
        }
        Ok(())
    }
}

async fn mount_probes(root: &Ctx, names: &[&'static str]) {
    let view = root.plugin(ProbePlugin {
        names: names.to_vec(),
    });
    view.running(Duration::from_secs(5))
        .await
        .expect("the probe plugin cannot start");
}

async fn control_session(kernel: &Kernel) -> Ctx {
    kernel
        .root
        .provide(rutis_bridge::LocalId(PeerId::new(KERNEL_ID).unwrap()))
        .expect("the kernel root already names itself");
    let control = Ctx::root().unwrap();
    control
        .provide(rutis_bridge::LocalId(PeerId::new("control-probe").unwrap()))
        .unwrap();
    let (kernel_side, control_side) = rutis_bridge::memory::pair();
    let (kernel_greeted, control_greeted) = tokio::try_join!(
        rutis_bridge::Session::handshake(&kernel.root, kernel_side),
        rutis_bridge::Session::handshake(&control, control_side),
    )
    .expect("the control session never greeted");
    kernel.root.plugin(kernel_greeted);
    control.plugin(control_greeted);
    control
}

async fn wait_imported(root: &Ctx, name: &'static str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if root
                .get_at::<dyn rutis_bridge::session::HostDispatch>(
                    &rutis_bridge::session::host_key(name),
                )
                .is_some()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} never reached the control root"));
}

async fn invoke_and_answer(
    probe: &mut WireProbe,
    registry: &Arc<EndpointRegistry>,
    endpoint: &str,
    read: u64,
) -> bool {
    let invoking = {
        let registry = registry.clone();
        let endpoint = endpoint.to_owned();
        tokio::spawn(async move {
            let reply: Result<Value, _> = registry
                .invoke(
                    &endpoint,
                    "fsHost",
                    "read",
                    (json!({ "path": "/probe.txt" }),),
                )
                .await;
            reply
        })
    };
    let caller = probe
        .read_until(Duration::from_secs(8), true, move |frame| {
            WireProbe::call_on(frame, read).is_some()
        })
        .await;
    let Some(caller) = caller else {
        return false;
    };
    let call = WireProbe::call_on(&caller, read).unwrap();
    probe.answer_call(&call, json!({ "data": "b2s=", "eof": true }));
    let invoked = tokio::time::timeout(Duration::from_secs(8), invoking)
        .await
        .expect("the invoke never settled")
        .expect("the invoke task panicked");
    invoked.is_ok()
}

#[test]
fn direct_deserialization_validates_endpoints_end_to_end() {
    let valid = json!({
        "endpoint-a": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "a-long-enough-token" } } },
            "exports": ["fsHost", "hostPlatform"],
        },
        "endpoint-b": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9998", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "b-plrn-hmdkwj-vqrxn" } } },
            "exports": ["*"],
        }
    });
    let config: EndpointsConfig = serde_json::from_str(&valid.to_string())
        .expect("a valid enrollment must deserialize directly");
    let round_tripped = serde_json::to_value(&config).unwrap();
    assert_eq!(
        round_tripped, valid,
        "direct serde round-trip did not preserve endpoint names: {round_tripped}"
    );

    let invalid_exports = json!({
        "endpoint-x": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "a-long-enough-token" } } },
            "exports": ["everything"],
        }
    });
    let outcome: Result<EndpointsConfig, _> = serde_json::from_str(&invalid_exports.to_string());
    let error =
        outcome.expect_err("an unknown capacity bypassed the validation of direct deserialization");
    let report = error.to_string();
    assert!(
        !report.contains("invalid JSON"),
        "a config validation failure was misreported as a JSON syntax error: {report}"
    );
    assert!(
        report.contains("endpoint-x") && report.contains("everything"),
        "direct serde rejection did not carry the validation reason: {report}"
    );
}

#[tokio::test]
async fn invalid_enrollment_fails_fast() {
    let bad = json!({
        "endpoint-x": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "credentials": { "bearerToken": "a-long-enough-token" }, "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" } } },
            "exports": ["everything"],
        }
    });
    let parsed = EndpointsConfig::parse(&bad.to_string());
    let error = match parsed {
        Ok(_) => panic!("an unknown capacity enrolled"),
        Err(error) => error,
    };
    assert!(
        matches!(error, EndpointConfigError::Invalid(_)),
        "a config validation failure must be an Invalid error, got {error:?}"
    );
    let report = error.to_string();
    assert!(
        !report.contains("invalid JSON"),
        "a config validation failure was misreported as a JSON syntax error: {report}"
    );
    assert!(
        report.contains("endpoint-x") && report.contains("everything"),
        "parse rejection did not carry the validation reason: {report}"
    );

    let shared = json!({
        "endpoint-a": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "credentials": { "bearerToken": "a-long-enough-token" }, "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" } } },
            "exports": []
        },
        "endpoint-b": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9998", "credentials": { "bearerToken": "a-long-enough-token" }, "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" } } },
            "exports": []
        }
    });
    let parsed = EndpointsConfig::parse(&shared.to_string());
    assert!(parsed.is_err(), "shared tokens enrolled: {parsed:?}");

    let fingerprint = "a".repeat(64);
    let shared_fingerprint = json!({
        "endpoint-a": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9996", "credentials": { "certificateFingerprint": fingerprint }, "tls": { "ca": "ca.pem" } } },
            "exports": []
        },
        "endpoint-b": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9995", "credentials": { "certificateFingerprint": fingerprint }, "tls": { "ca": "ca.pem" } } },
            "exports": []
        }
    });
    let parsed = EndpointsConfig::parse(&shared_fingerprint.to_string());
    assert!(parsed.is_err(), "shared fingerprints enrolled: {parsed:?}");

    let missing = json!({
        "endpoint-tls": {
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9997",
                "credentials": { "bearerToken": "a-long-enough-token" },
                "tls": { "certificate": "/nonexistent/cert.pem", "privateKey": "/nonexistent/key.pem" }
            } },
            "exports": []
        }
    });
    let config = EndpointsConfig::parse(&missing.to_string()).unwrap();
    let kernel_id = PeerId::new(KERNEL_ID).unwrap();
    let root = Ctx::root().unwrap();
    let (plugin, _registry) = EndpointLinkPlugin::new(kernel_id, config);
    let view = root.plugin(plugin);
    let outcome = view.running(Duration::from_secs(10)).await;
    assert!(outcome.is_err(), "a missing TLS file mounted: {outcome:?}");
    root.shutdown().await.ok();
}

#[test]
fn parse_classifies_validation_errors_apart_from_json_syntax_errors() {
    let syntax_error = EndpointsConfig::parse("{");
    let error = match syntax_error {
        Ok(_) => panic!("a truncated enrollment parsed"),
        Err(error) => error,
    };
    assert!(
        matches!(error, EndpointConfigError::Invalid(_)),
        "a JSON syntax error must be an Invalid error, got {error:?}"
    );
    assert!(
        error.to_string().contains("invalid JSON: "),
        "a JSON syntax error lost its invalid JSON marker: {error}"
    );

    let validation_error = json!({
        "endpoint-x": {
            "link": { "endpointConnects": { "listen": "127.0.0.1:9999", "tls": { "certificate": "server.pem", "privateKey": "server-key.pem", "ca": null, "systemRoots": null }, "credentials": { "bearerToken": "a-long-enough-token" } } },
            "exports": ["everything"],
        }
    });
    let error = match EndpointsConfig::parse(&validation_error.to_string()) {
        Ok(_) => panic!("an unknown capacity enrolled"),
        Err(error) => error,
    };
    assert!(
        matches!(error, EndpointConfigError::Invalid(_)),
        "a config validation failure must be an Invalid error, got {error:?}"
    );
    assert!(
        !error.to_string().contains("invalid JSON"),
        "a config validation failure was misreported as a JSON syntax error: {error}"
    );
}

#[test]
fn production_entries_refuse_plaintext_and_missing_credentials() {
    let plaintext_listener = json!({
        "endpoint-x": {
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9999",
                "credentials": { "bearerToken": "a-long-enough-token" }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&plaintext_listener.to_string())
        .expect_err("a listener without tls enrolled through the production entry");
    assert!(
        error.to_string().contains("encrypted"),
        "the plaintext refusal must name encryption: {error}"
    );

    let missing_credentials = json!({
        "endpoint-x": {
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9999",
                "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&missing_credentials.to_string())
        .expect_err("a listener without credentials enrolled through the production entry");
    assert!(
        error.to_string().contains("credential"),
        "the missing-credentials refusal must name credential: {error}"
    );

    let plaintext_dial = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:9997/rutis",
                "credentials": { "bearerToken": "a-long-enough-token" }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&plaintext_dial.to_string())
        .expect_err("a ws:// dial enrolled through the production entry");
    assert!(
        error.to_string().contains("wss"),
        "the ws refusal must name wss: {error}"
    );

    let dial_without_credentials = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:9997/rutis",
                "tls": {
                    "certificate": "server.pem",
                    "privateKey": "server-key.pem",
                    "ca": "ca.pem"
                }
            } },
            "exports": [],
        }
    });
    let error = EndpointsConfig::parse(&dial_without_credentials.to_string())
        .expect_err("a kernelConnects enrollment without credentials passed the production entry");
    assert!(
        error.to_string().contains("credentials"),
        "the missing-credentials refusal must name credentials: {error}"
    );

    let deser: Result<EndpointsConfig, _> = serde_json::from_str(&plaintext_listener.to_string());
    assert!(
        deser.is_err(),
        "direct deserialization bypassed the production transport rules: {deser:?}"
    );

    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        "endpoint-x".to_owned(),
        serde_json::from_value::<EndpointRecord>(plaintext_listener["endpoint-x"].clone()).unwrap(),
    );
    let testing = EndpointsConfig::new_for_testing(endpoints);
    assert!(
        testing.is_ok(),
        "the testing constructor keeps accepting plaintext links: {testing:?}"
    );
}

type Frame = serde_json::Value;

struct WireProbe {
    endpoint: String,
    sender: Arc<Mutex<Box<dyn rutis_bridge::channel::Sender>>>,
    closer: Arc<dyn rutis_bridge::channel::Closer>,
    incoming: tokio::sync::mpsc::UnboundedReceiver<Result<Option<Frame>, String>>,
    next_invoke: AtomicU64,
    next_reference: AtomicU64,
    stash: Vec<Frame>,
}

impl WireProbe {
    async fn dial_as_kernel(
        endpoint: &str,
        url: &str,
        credential: Option<&rutis_bridge::websocket::Credential>,
    ) -> Self {
        let channel = rutis_bridge::websocket::dial(
            url,
            "rutis.5",
            credential,
            &rutis_bridge::websocket::Trust::default(),
            &rutis_bridge::websocket::Limits::default(),
        )
        .await
        .unwrap_or_else(|error| panic!("probe could not dial {url}: {error}"));
        Self::from_channel(endpoint, channel)
    }


    fn from_channel(endpoint: &str, channel: rutis_bridge::channel::Channel) -> Self {
        let rutis_bridge::channel::Channel {
            sender,
            mut receiver,
            closer,
        } = channel;
        let sender = Arc::new(Mutex::new(sender));
        let (frames_tx, frames_rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            loop {
                let item = match receiver.recv() {
                    Ok(Some(bytes)) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                        Ok(frame) => Ok(Some(frame)),
                        Err(error) => Err(format!("a frame was not JSON: {error}")),
                    },
                    Ok(None) => Ok(None),
                    Err(error) => Err(format!("the wire errored: {error}")),
                };
                let terminal = !matches!(item, Ok(Some(_)));
                if frames_tx.send(item).is_err() {
                    return;
                }
                if terminal {
                    return;
                }
            }
        });
        WireProbe {
            endpoint: endpoint.to_owned(),
            sender,
            closer,
            incoming: frames_rx,
            next_invoke: AtomicU64::new(1),
            next_reference: AtomicU64::new(1),
            stash: Vec::new(),
        }
    }

    fn write(&self, frame: serde_json::Value) -> Result<(), String> {
        let bytes = serde_json::to_vec(&frame).unwrap();
        self.sender
            .lock()
            .unwrap()
            .send(&bytes)
            .map_err(|error| format!("the write failed: {error}"))
    }


    fn hello(&self) -> serde_json::Value {
        json!({
            "op": "hello",
            "version": 5,
            "endpoint": self.endpoint,
            "capabilities": ["node"],
        })
    }

    fn send_hello(&self) {
        self.write(self.hello()).expect("the hello must go out");
    }

    fn send_service_offers(&self) {
        let id = self.invoke_id();
        let version = self.next_invoke.load(Ordering::SeqCst);
        self.write(json!({
            "op": "invoke",
            "id": id,
            "path": [],
            "target": "",
            "method": "link.offers",
            "args": {"type": "list", "value": [
                {"type": "record", "value": {
                    "families": {"type": "list", "value": [
                        {"type": "data", "value": "services"}
                    ]},
                    "version": {"type": "data", "value": version},
                    "since": {"type": "record", "value": {}}
                }}
            ]}
        }))
        .expect("the offers must go out");
    }

    fn invoke_id(&self) -> String {
        format!(
            "{}:{}",
            self.endpoint,
            self.next_invoke.fetch_add(1, Ordering::SeqCst)
        )
    }

    fn send_invoke(&self, target: &str, method: &str, args: serde_json::Value) -> String {
        let id = self.invoke_id();
        self.write(json!({
            "op": "invoke",
            "id": id,
            "path": [],
            "target": target,
            "method": method,
            "args": {"type": "list", "value": args}
        }))
        .unwrap_or_else(|error| panic!("{}: the invoke must go out: {error}", self.endpoint));
        id
    }

    fn answer_invoke(&self, id: &str) {
        let _ = self.write(json!({
            "op": "return",
            "id": id,
            "value": {"type": "undefined"}
        }));
    }

    fn send_await(&self, reference: u64) -> String {
        let id = self.invoke_id();
        self.write(json!({
            "op": "await",
            "id": id,
            "path": [],
            "reference": reference,
            "sync": false
        }))
        .expect("the await must go out");
        id
    }

    fn future_of(frame: &Frame) -> Option<u64> {
        let value = frame.get("value")?;
        (value.get("type").and_then(|t| t.as_str()) == Some("reference"))
            .then(|| value.get("value"))
            .flatten()
            .filter(|v| v.get("kind").and_then(|k| k.as_str()) == Some("future"))
            .and_then(|v| v.get("id"))
            .and_then(|i| i.as_u64())
    }

    async fn settle_invoke(&mut self, invoke: &str, within: Duration) -> Option<Frame> {
        let first = self.reply_to(invoke, within).await?;
        if let Some(future) = Self::future_of(&first) {
            let awaiting = self.send_await(future);
            self.reply_to(&awaiting, within).await
        } else {
            Some(first)
        }
    }

    async fn wait_wire_closed(&mut self, within: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            match tokio::time::timeout(left, self.incoming.recv()).await {
                Ok(Some(Ok(Some(frame)))) => {
                    if frame.get("op").and_then(|op| op.as_str()) == Some("invoke")
                        && let Some(id) = frame.get("id").and_then(|id| id.as_str())
                    {
                        self.answer_invoke(id);
                    }
                }
                Ok(Some(Ok(None))) | Ok(Some(Err(_))) | Ok(None) => return true,
                Err(_) => return false,
            }
        }
    }

    fn reference_value(id: u64) -> serde_json::Value {
        json!({
            "type": "reference",
            "value": {"id": id, "home": false, "kind": "function", "origin": []}
        })
    }


    fn tagged_data(data: serde_json::Value) -> serde_json::Value {
        json!({"type": "data", "value": data})
    }

    fn send_announce(
        &self,
        name: &str,
        methods: &[&str],
        version: u64,
    ) -> (String, std::collections::BTreeMap<String, u64>) {
        let (frame, references) = self.announce_frame(name, methods, version);
        let id = frame
            .get("id")
            .and_then(|id| id.as_str())
            .unwrap_or_default()
            .to_owned();
        self.write(frame).expect("the announce must go out");
        (id, references)
    }

    fn announce_frame(
        &self,
        name: &str,
        methods: &[&str],
        version: u64,
    ) -> (serde_json::Value, std::collections::BTreeMap<String, u64>) {
        let mut service = serde_json::Map::new();
        let mut shape = serde_json::Map::new();
        let mut references = std::collections::BTreeMap::new();
        for method in methods {
            let reference = self.next_reference.fetch_add(1, Ordering::SeqCst);
            service.insert(method.to_string(), Self::reference_value(reference));
            shape.insert(method.to_string(), json!("sync"));
            references.insert(method.to_string(), reference);
        }
        let mut record = serde_json::Map::new();
        record.insert("name".to_owned(), Self::tagged_data(json!(name)));
        record.insert(
            "service".to_owned(),
            json!({"type": "record", "value": service}),
        );
        record.insert(
            "shape".to_owned(),
            Self::tagged_data(serde_json::Value::Object(shape)),
        );
        record.insert("version".to_owned(), Self::tagged_data(json!(version)));
        record.insert("plugin".to_owned(), Self::tagged_data(json!("probe")));
        let id = self.invoke_id();
        (
            json!({
                "op": "invoke",
                "id": id,
                "path": [],
                "target": "",
                "method": "services.announce",
                "args": {"type": "list", "value": [{"type": "record", "value": record}]}
            }),
            references,
        )
    }

    fn answer_call(&self, id: &str, data: serde_json::Value) {
        let _ = self.write(json!({
            "op": "return",
            "id": id,
            "value": Self::tagged_data(data)
        }));
    }

    fn call_on(frame: &Frame, reference: u64) -> Option<String> {
        if frame.get("op").and_then(|op| op.as_str()) == Some("call")
            && frame.get("reference").and_then(|r| r.as_u64()) == Some(reference)
        {
            return frame
                .get("id")
                .and_then(|id| id.as_str())
                .map(str::to_owned);
        }
        None
    }

    fn close(self) {
        self.closer.close(rutis_bridge::channel::Close::Done);
    }
}
impl WireProbe {
    async fn read_until(
        &mut self,
        within: Duration,
        answer_invokes: bool,
        wanted: impl Fn(&Frame) -> bool,
    ) -> Option<Frame> {
        let deadline = tokio::time::Instant::now() + within;
        if let Some(position) = self.stash.iter().position(&wanted) {
            return Some(self.stash.remove(position));
        }
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            match tokio::time::timeout(left, self.incoming.recv()).await {
                Ok(Some(Ok(Some(frame)))) => {
                    if answer_invokes
                        && frame.get("op").and_then(|op| op.as_str()) == Some("invoke")
                        && let Some(id) = frame.get("id").and_then(|id| id.as_str())
                    {
                        self.answer_invoke(id);
                    }
                    if wanted(&frame) {
                        return Some(frame);
                    }
                    self.stash.push(frame);
                }
                Ok(Some(Ok(None))) | Ok(Some(Err(_))) | Ok(None) => return None,
                Err(_) => return None,
            }
        }
    }



    fn replies_to(frame: &Frame, id: &str) -> bool {
        let op = frame.get("op").and_then(|op| op.as_str());
        (op == Some("return") || op == Some("throw")) && frame.get("id") == Some(&json!(id))
    }

    async fn reply_to(&mut self, id: &str, within: Duration) -> Option<Frame> {
        let target = id.to_owned();
        self.read_until(within, true, move |frame| Self::replies_to(frame, &target))
            .await
    }

    fn announced_names(frame: &Frame) -> Vec<String> {
        if frame.get("op").and_then(|op| op.as_str()) != Some("invoke")
            || frame.get("method").and_then(|m| m.as_str()) != Some("services.announce")
        {
            return Vec::new();
        }
        frame
            .pointer("/args/value")
            .and_then(|list| list.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|entry| {
                        entry
                            .pointer("/value/name/value")
                            .and_then(|name| name.as_str())
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn collect_announced_names(&mut self, within: Duration) -> Vec<String> {
        let _ = self.read_until(within, true, |_| false).await;
        let mut names = Vec::new();
        let mut kept = Vec::new();
        for frame in self.stash.drain(..) {
            let found = Self::announced_names(&frame);
            if found.is_empty() {
                kept.push(frame);
            } else {
                names.extend(found);
            }
        }
        self.stash = kept;
        names
    }

}

#[tokio::test]
async fn revoke_closes_the_wire_against_held_references() {
    tracing_log();
    let port = pick_port();
    let bearer = token("revoke-wire");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost"]);
    let config = config_for(vec![("endpoint-revoke-wire", record)]);
    let kernel = mount_kernel(config).await;

    let mut probe = WireProbe::dial_as_kernel(
        "endpoint-revoke-wire",
        &format!("ws://{listen}/rutis"),
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
    )
    .await;
    probe.send_hello();
    probe.send_service_offers();
    let (announced, references) = probe.send_announce("fsHost", &["read"], 1);
    probe
        .settle_invoke(&announced, Duration::from_secs(5))
        .await
        .expect("the fsHost announce never settled");
    wait_connected(&kernel.registry, "endpoint-revoke-wire").await;

    let read = references["read"];
    assert!(
        invoke_and_answer(&mut probe, &kernel.registry, "endpoint-revoke-wire", read).await,
        "the announced fsHost never served before the revoke"
    );

    let in_flight = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            let reply: Result<Value, _> = registry
                .invoke(
                    "endpoint-revoke-wire",
                    "fsHost",
                    "read",
                    (json!({ "path": "/in-flight.txt" }),),
                )
                .await;
            reply
        })
    };
    let caller = probe
        .read_until(Duration::from_secs(8), true, move |frame| {
            WireProbe::call_on(frame, read).is_some()
        })
        .await
        .expect("the in-flight invoke never reached the endpoint");
    let call = WireProbe::call_on(&caller, read).expect("the frame was no call");

    let retired = kernel
        .registry
        .revoke("endpoint-revoke-wire", "enrollment withdrawn")
        .await
        .unwrap();
    assert!(retired, "a live connection was not retired");
    probe.answer_call(&call, json!({ "data": "b2s=", "eof": true }));

    let reply = tokio::time::timeout(TIMEOUT, in_flight)
        .await
        .expect("the in-flight invoke never settled after the revoke")
        .expect("the in-flight invoke task panicked");
    assert!(
        reply.is_err(),
        "the in-flight invoke survived the revoke: {reply:?}"
    );

    assert!(
        probe.wait_wire_closed(Duration::from_secs(5)).await,
        "the wire outlived the revoke's return"
    );

    probe.close();
    kernel.shutdown().await;
}

#[tokio::test]
async fn replacement_never_exposes_the_retired_generation() {
    tracing_log();
    let port = pick_port();
    let bearer = token("replace");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost"]);
    let config = config_for(vec![("endpoint-replace", record)]);
    let kernel = mount_kernel(config).await;

    let url = format!("ws://{listen}/rutis");
    let credential = rutis_bridge::websocket::Credential::Bearer(bearer.clone());
    let mut first = WireProbe::dial_as_kernel("endpoint-replace", &url, Some(&credential)).await;
    first.send_hello();
    first.send_service_offers();
    let (announced, references) = first.send_announce("fsHost", &["read"], 1);
    first
        .settle_invoke(&announced, Duration::from_secs(5))
        .await
        .expect("the first connection's fsHost announce never settled");
    wait_connected(&kernel.registry, "endpoint-replace").await;
    let read = references["read"];
    assert!(
        invoke_and_answer(&mut first, &kernel.registry, "endpoint-replace", read).await,
        "the first generation never served"
    );

    let mut candidate =
        WireProbe::dial_as_kernel("endpoint-replace", &url, Some(&credential)).await;
    let candidate_greeted = candidate
        .read_until(Duration::from_secs(5), false, |frame| {
            frame.get("op").and_then(|op| op.as_str()) == Some("hello")
        })
        .await
        .is_some();
    assert!(candidate_greeted, "the candidate was never delivered");

    assert!(
        !first.wait_wire_closed(Duration::from_millis(500)).await,
        "an unadmitted candidate closed the live generation's wire"
    );
    assert!(
        invoke_and_answer(&mut first, &kernel.registry, "endpoint-replace", read).await,
        "an unadmitted candidate silenced the live generation"
    );

    candidate.send_hello();
    candidate.send_service_offers();
    let (announced2, references2) = candidate.send_announce("fsHost", &["read"], 1);
    candidate
        .settle_invoke(&announced2, Duration::from_secs(5))
        .await
        .expect("the replacement's fsHost announce never settled");

    assert!(
        first.wait_wire_closed(Duration::from_secs(8)).await,
        "the retired generation's wire outlived its replacement's admission"
    );
    assert!(
        invoke_and_answer(
            &mut candidate,
            &kernel.registry,
            "endpoint-replace",
            references2["read"]
        )
        .await,
        "the replacement never served after its admission"
    );
    candidate.close();
    first.close();
    kernel.shutdown().await;
}

#[tokio::test]
async fn concurrent_revokes_all_wait_for_the_wire_to_die() {
    tracing_log();
    let port = pick_port();
    let bearer = token("revoke-two");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost"]);
    let config = config_for(vec![("endpoint-revoke-two", record)]);
    let kernel = mount_kernel(config).await;

    let mut probe = WireProbe::dial_as_kernel(
        "endpoint-revoke-two",
        &format!("ws://{listen}/rutis"),
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
    )
    .await;
    probe.send_hello();
    probe.send_service_offers();
    let (announced, references) = probe.send_announce("fsHost", &["read"], 1);
    probe
        .settle_invoke(&announced, Duration::from_secs(5))
        .await
        .expect("the fsHost announce never settled");
    wait_connected(&kernel.registry, "endpoint-revoke-two").await;

    let read = references["read"];
    let in_flight = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            let reply: Result<Value, _> = registry
                .invoke(
                    "endpoint-revoke-two",
                    "fsHost",
                    "read",
                    (json!({ "path": "/in-flight.txt" }),),
                )
                .await;
            reply
        })
    };
    let caller = probe
        .read_until(Duration::from_secs(8), true, move |frame| {
            WireProbe::call_on(frame, read).is_some()
        })
        .await
        .expect("the in-flight invoke never reached the endpoint");
    let call = WireProbe::call_on(&caller, read).expect("the frame was no call");

    let mut first = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            registry
                .revoke("endpoint-revoke-two", "enrollment withdrawn")
                .await
        })
    };
    let mut second = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            registry
                .revoke("endpoint-revoke-two", "enrollment withdrawn")
                .await
        })
    };
    let (first_done, first_retired) = tokio::select! {
        done = &mut first => {
            probe.answer_call(&call, json!({ "data": "b2s=", "eof": true }));
            (true, done.unwrap().unwrap())
        }
        done = &mut second => {
            probe.answer_call(&call, json!({ "data": "b2s=", "eof": true }));
            (false, done.unwrap().unwrap())
        }
    };
    let second_retired = if first_done {
        second.await.unwrap().unwrap()
    } else {
        first.await.unwrap().unwrap()
    };
    assert_ne!(
        first_retired, second_retired,
        "concurrent revokes must report exactly one retirement: first={first_retired} second={second_retired}"
    );

    let reply = tokio::time::timeout(TIMEOUT, in_flight)
        .await
        .expect("the in-flight invoke never settled after the revokes")
        .expect("the in-flight invoke task panicked");
    assert!(
        reply.is_err(),
        "the in-flight invoke survived two returned revokes: {reply:?}"
    );
    assert!(
        probe.wait_wire_closed(Duration::from_secs(5)).await,
        "the wire outlived two returned revokes"
    );

    probe.close();
    kernel.shutdown().await;
}

#[tokio::test]
async fn unenrolled_kernel_services_are_refused_at_the_receiving_end() {
    tracing_log();
    let port = pick_port();
    let bearer = token("wire-negative");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost"]);
    let config = config_for(vec![("endpoint-wire-negative", record)]);
    let kernel = mount_kernel(config).await;
    mount_probes(&kernel.root, &["secretService", "workspaceProbe"]).await;

    let mut probe = WireProbe::dial_as_kernel(
        "endpoint-wire-negative",
        &format!("ws://{listen}/rutis"),
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
    )
    .await;
    probe.send_hello();
    probe.send_service_offers();

    let (announced, references) = probe.send_announce("fsHost", &["read"], 1);
    probe
        .settle_invoke(&announced, Duration::from_secs(5))
        .await
        .expect("the fsHost announce never settled");
    wait_connected(&kernel.registry, "endpoint-wire-negative").await;

    let read = references["read"];
    assert!(
        invoke_and_answer(&mut probe, &kernel.registry, "endpoint-wire-negative", read).await,
        "the endpoint's announced fsHost never served the kernel"
    );

    let enumerated = probe
        .collect_announced_names(Duration::from_millis(700))
        .await;
    assert!(
        enumerated.is_empty(),
        "the kernel announced services of its own to the endpoint: {enumerated:?}"
    );

    for name in ["secretService", "workspaceProbe"] {
        let target = format!("row:{name}");
        let invoke = probe.send_invoke(&target, "ping", json!([]));
        let reply = probe
            .reply_to(&invoke, Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("an invoke of {target} went unanswered"));
        assert_eq!(
            reply.get("op").and_then(|op| op.as_str()),
            Some("throw"),
            "a direct invoke of {target} was not thrown: {reply:?}"
        );
        let message = reply
            .pointer("/error/message")
            .and_then(|m| m.as_str())
            .unwrap_or("");
        assert!(
            message.contains("is not available"),
            "{target} did not reach the row entry's lookup: {reply:?}"
        );
    }

    probe.close();
    kernel.shutdown().await;
}

#[tokio::test]
async fn kernel_connects_configurations_validate_their_tls_roles() {
    let testing_config = |document: &Value| {
        let mut endpoints = std::collections::BTreeMap::new();
        for (id, record) in document.as_object().unwrap() {
            endpoints.insert(
                id.clone(),
                serde_json::from_value::<EndpointRecord>(record.clone()).unwrap(),
            );
        }
        EndpointsConfig::new_for_testing(endpoints)
    };
    let fingerprint = "a".repeat(64);

    let no_ca = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:9997/rutis",
                "credentials": { "certificateFingerprint": fingerprint },
                "clientCertificate": "client.pem",
                "clientKey": "client-key.pem"
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&no_ca);
    assert!(
        parsed.is_err(),
        "fingerprint admission without tls.ca enrolled: {parsed:?}"
    );

    let wss_without_listener_identity = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:9997/rutis",
                "credentials": { "bearerToken": "a-mkql-wssroles-abc" },
                "tls": { "ca": "ca.pem" }
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&wss_without_listener_identity);
    assert!(
        parsed.is_err(),
        "a wss dial without the listener's certificate enrolled: {parsed:?}"
    );

    let consistent = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:9997/rutis",
                "credentials": { "certificateFingerprint": fingerprint },
                "clientCertificate": "client.pem",
                "clientKey": "client-key.pem",
                "tls": {
                    "certificate": "server.pem",
                    "privateKey": "server-key.pem",
                    "ca": "ca.pem"
                }
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&consistent);
    assert!(
        parsed.is_ok(),
        "a consistent kernelConnects enrollment was rejected: {parsed:?}"
    );

    let ws_with_tls = json!({
        "endpoint-x": {
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:9997/rutis",
                "credentials": { "bearerToken": "a-mkql-namespace-abc" },
                "tls": {
                    "certificate": "server.pem",
                    "privateKey": "server-key.pem",
                    "ca": "ca.pem"
                }
            }},
            "exports": [],
        }
    });
    let parsed = testing_config(&ws_with_tls);
    assert!(
        parsed.is_err(),
        "a ws:// enrollment carrying TLS configuration was accepted: {parsed:?}"
    );
}

#[tokio::test]
async fn wildcard_readiness_at_the_deadline_is_decided_by_the_facts() {
    tracing_log();
    let port = pick_port();
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let bearer_ready = token("deadline-ready");
    let bearer_miss = token("deadline-miss");
    let config = config_for(vec![
        (
            "endpoint-deadline-ready",
            record_dial_in(listen, &bearer_ready, &["*"]),
        ),
        (
            "endpoint-deadline-miss",
            record_dial_in(listen, &bearer_miss, &["*"]),
        ),
    ]);
    let kernel = mount_kernel(config).await;

    let hold_ready = kernel
        .registry
        .hold_next_export_wait("endpoint-deadline-ready");
    let mut ready_probe = WireProbe::dial_as_kernel(
        "endpoint-deadline-ready",
        &format!("ws://{listen}/rutis"),
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer_ready)),
    )
    .await;
    ready_probe.send_hello();
    ready_probe.send_service_offers();
    let (fs_announced, fs_refs) = ready_probe.send_announce("fsHost", &["read"], 1);
    let fs_settled = ready_probe
        .settle_invoke(&fs_announced, Duration::from_secs(5))
        .await
        .expect("fsHost announce must settle");
    assert_eq!(
        fs_settled.get("op").and_then(|op| op.as_str()),
        Some("return"),
        "fsHost announce did not return cleanly: {fs_settled:?}"
    );
    tokio::time::timeout(TIMEOUT, hold_ready.reached())
        .await
        .expect("await_exports never reached the pre-select hold");

    let (platform_announced, _) = ready_probe.send_announce("hostPlatform", &["info"], 2);
    let platform_settled = ready_probe
        .settle_invoke(&platform_announced, Duration::from_secs(5))
        .await
        .expect("hostPlatform announce must settle while held");
    assert_eq!(
        platform_settled.get("op").and_then(|op| op.as_str()),
        Some("return"),
        "hostPlatform announce did not return cleanly: {platform_settled:?}"
    );
    tokio::task::yield_now().await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    hold_ready.release();

    wait_connected(&kernel.registry, "endpoint-deadline-ready").await;
    let read_ref = fs_refs["read"];
    let invoking = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            let reply: Result<Value, _> = registry
                .invoke(
                    "endpoint-deadline-ready",
                    "fsHost",
                    "read",
                    (json!({ "path": "/deadline.txt" }),),
                )
                .await;
            reply
        })
    };
    let caller = ready_probe
        .read_until(Duration::from_secs(8), true, move |frame| {
            WireProbe::call_on(frame, read_ref).is_some()
        })
        .await
        .expect("connected endpoint never invoked fsHost.read");
    let call_id = WireProbe::call_on(&caller, read_ref).unwrap();
    ready_probe.answer_call(&call_id, json!({ "data": "b2s=", "eof": true }));
    let invoked = tokio::time::timeout(Duration::from_secs(8), invoking)
        .await
        .expect("first invoke never settled")
        .expect("invoke task panicked");
    assert!(
        invoked.is_ok(),
        "first invoke on same-tick ready endpoint failed: {invoked:?}"
    );
    ready_probe.close();

    let before_select = kernel
        .registry
        .hold_next_export_wait("endpoint-deadline-miss");
    let after_dispose = kernel
        .registry
        .hold_next_export_deadline_dispose("endpoint-deadline-miss");
    let log_start = captured_log().len();
    let mut miss_probe = WireProbe::dial_as_kernel(
        "endpoint-deadline-miss",
        &format!("ws://{listen}/rutis"),
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer_miss)),
    )
    .await;
    miss_probe.send_hello();
    miss_probe.send_service_offers();
    let (fs_announced, _) = miss_probe.send_announce("fsHost", &["read"], 1);
    let fs_settled = miss_probe
        .settle_invoke(&fs_announced, Duration::from_secs(5))
        .await
        .expect("fsHost announce must settle for miss case");
    assert_eq!(
        fs_settled.get("op").and_then(|op| op.as_str()),
        Some("return"),
        "fsHost announce did not return cleanly: {fs_settled:?}"
    );
    tokio::time::timeout(TIMEOUT, before_select.reached())
        .await
        .expect("await_exports never reached before_select hold for miss case");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    before_select.release();

    tokio::time::timeout(TIMEOUT, after_dispose.reached())
        .await
        .expect("await_exports never reached deadline-dispose hold");

    let (late_platform, _) = miss_probe.send_announce("hostPlatform", &["info"], 2);
    let late_settled = miss_probe
        .settle_invoke(&late_platform, Duration::from_secs(5))
        .await
        .expect("late hostPlatform announce must settle while held after dispose");
    assert_eq!(
        late_settled.get("op").and_then(|op| op.as_str()),
        Some("return"),
        "late hostPlatform announce did not return cleanly: {late_settled:?}"
    );
    after_dispose.release();

    assert!(
        miss_probe.wait_wire_closed(Duration::from_secs(5)).await,
        "expired candidate wire did not close"
    );
    let miss_connected = kernel.registry.statuses().iter().any(|status| {
        status.endpoint == "endpoint-deadline-miss" && status.status == ConnectionStatus::Connected
    });
    assert!(
        !miss_connected,
        "endpoint missing hostPlatform at the deadline must not connect"
    );
    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let log = captured_log();
            let slice = &log[log_start..];
            if slice.contains("endpoint endpoint-deadline-miss exports never arrived:") {
                return slice.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("deadline rejection log line never appeared");
    assert!(
        observed.contains("endpoint endpoint-deadline-miss exports never arrived: hostPlatform"),
        "deadline rejection recomputed missing after dispose: {observed}"
    );

    miss_probe.close();
    kernel.shutdown().await;
}

#[tokio::test]
async fn wildcard_enrollment_connects_only_when_every_export_arrived() {
    tracing_log();
    let port = pick_port();
    let bearer = token("wildcard-ready");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["*"]);
    let config = config_for(vec![("endpoint-wildcard-ready", record.clone())]);
    let kernel = mount_kernel(config).await;

    let mut probe = WireProbe::dial_as_kernel(
        "endpoint-wildcard-ready",
        &format!("ws://{listen}/rutis"),
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
    )
    .await;
    probe.send_hello();
    probe.send_service_offers();

    let is_connected = || {
        kernel.registry.statuses().iter().any(|status| {
            status.endpoint == "endpoint-wildcard-ready"
                && status.status == ConnectionStatus::Connected
        })
    };

    let (fs_announced, references) = probe.send_announce("fsHost", &["read"], 1);
    let fs_settled = probe
        .settle_invoke(&fs_announced, Duration::from_secs(5))
        .await;
    assert!(
        fs_settled.is_some(),
        "the fsHost announce never settled: the kernel's import never completed"
    );
    let negative = tokio::time::sleep(Duration::from_millis(700));
    negative.await;
    assert!(
        !is_connected(),
        "the endpoint went Connected with hostPlatform still unannounced"
    );

    let (platform_announced, _) = probe.send_announce("hostPlatform", &["info"], 2);
    let platform_settled = probe
        .settle_invoke(&platform_announced, Duration::from_secs(5))
        .await;
    assert!(
        platform_settled.is_some(),
        "the hostPlatform announce never settled: the kernel's import never completed"
    );
    wait_connected(&kernel.registry, "endpoint-wildcard-ready").await;

    let read = references["read"];
    let invoking = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            let reply: Result<Value, _> = registry
                .invoke(
                    "endpoint-wildcard-ready",
                    "fsHost",
                    "read",
                    (json!({ "path": "/seed.txt" }),),
                )
                .await;
            reply
        })
    };
    let caller = probe
        .read_until(Duration::from_secs(8), true, move |frame| {
            WireProbe::call_on(frame, read).is_some()
        })
        .await
        .expect("the kernel never called the announced fsHost.read reference");
    let call = WireProbe::call_on(&caller, read).unwrap();
    probe.answer_call(&call, json!({ "data": "aGVsbG8", "eof": true }));
    let invoked = tokio::time::timeout(Duration::from_secs(8), invoking)
        .await
        .expect("the first invoke never settled")
        .expect("the invoke task panicked");
    assert!(
        invoked.is_ok(),
        "the first invoke of a connected wildcard link failed: {invoked:?}"
    );

    probe.close();
    kernel.shutdown().await;
}
