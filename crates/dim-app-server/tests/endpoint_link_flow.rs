use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dim_app_server::endpoint::config::{
    Credentials, EndpointConfigError, EndpointDialIn, EndpointRecord, EndpointsConfig,
    LinkDirection,
};
use dim_app_server::endpoint::host::{EndpointHostConfig, run_endpoint_host};
use dim_app_server::endpoint::registry::EndpointRegistry;
use dim_app_server::endpoint::{ConnectionStatus, EndpointLinkPlugin};
use rutis::Ctx;
use rutis::host::CtxHost;
use rutis_bridge::channel::PeerId;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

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

fn tempdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dm-endpoint-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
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

fn kernel_mount_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn endpoint_settings_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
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
    let _serial = kernel_mount_lock().lock().await;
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

struct Endpoint {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<Result<(), dim_app_server::endpoint::host::EndpointHostError>>,
    _dir: std::path::PathBuf,
}

fn start_endpoint(
    endpoint: &str,
    record: &EndpointRecord,
    roots: Vec<std::path::PathBuf>,
) -> Endpoint {
    start_endpoint_with_certificate(endpoint, record, roots, None)
}

fn start_endpoint_with_certificate(
    endpoint: &str,
    record: &EndpointRecord,
    roots: Vec<std::path::PathBuf>,
    certificate: Option<(&std::path::PathBuf, &std::path::PathBuf)>,
) -> Endpoint {
    let dir = tempdir(endpoint);
    let mut config = EndpointHostConfig::from_enrollment_for_testing(
        endpoint,
        PeerId::new(KERNEL_ID).unwrap(),
        record,
        roots,
        certificate,
    )
    .unwrap();
    let home = dir.join("settings");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("execution.json"),
        r#"{"sandbox": true, "network": true, "env": []}"#,
    )
    .unwrap();
    config.home = Some(home);
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let task = tokio::spawn(async move { run_endpoint_host(config, stopping).await });
    Endpoint {
        stop,
        task,
        _dir: dir,
    }
}

impl Endpoint {
    async fn shutdown(self) -> bool {
        self.stop.cancel();
        match tokio::time::timeout(Duration::from_secs(15), self.task).await {
            Ok(Ok(Ok(()))) => true,
            other => {
                eprintln!("endpoint host did not stop cleanly: {other:?}");
                false
            }
        }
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

fn start_endpoint_with_home(
    endpoint: &str,
    record: &EndpointRecord,
    roots: Vec<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> Endpoint {
    let dir = tempdir(endpoint);
    let mut config = EndpointHostConfig::from_enrollment_for_testing(
        endpoint,
        PeerId::new(KERNEL_ID).unwrap(),
        record,
        roots,
        None,
    )
    .unwrap();
    config.home = home;
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let task = tokio::spawn(async move { run_endpoint_host(config, stopping).await });
    Endpoint {
        stop,
        task,
        _dir: dir,
    }
}

struct TempTree(std::path::PathBuf);

impl TempTree {
    fn new(tag: &str) -> Self {
        Self(tempdir(tag))
    }
}

impl std::ops::Deref for TempTree {
    type Target = std::path::PathBuf;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn_args(
    work: &std::path::Path,
    task: &str,
    command: &str,
    extra: serde_json::Map<String, Value>,
) -> (Value, rutis_bridge::session::Dynamic) {
    let mut input = serde_json::json!({
        "taskId": task,
        "command": command,
        "cwd": work.to_string_lossy(),
        "workspace": work.to_string_lossy(),
        "roots": [work.to_string_lossy()],
        "outputDir": work.to_string_lossy(),
        "confine": "none"
    });
    if let Value::Object(object) = &mut input {
        for (key, value) in extra {
            object.insert(key, value);
        }
    }
    (input, never_cancelled())
}

async fn spawn_and_wait(
    registry: &EndpointRegistry,
    endpoint: &str,
    work: &std::path::Path,
    task: &str,
    command: &str,
) -> Value {
    let args = spawn_args(work, task, command, Default::default());
    let _: Value = invoke_exported(registry, endpoint, "hostPlatform", "spawn", args)
        .await
        .unwrap();
    invoke_exported(
        registry,
        endpoint,
        "hostPlatform",
        "wait",
        (
            json!({ "taskId": task, "timeoutMs": 30_000 }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap()
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn endpoint_settings_home(switches: &str) -> std::path::PathBuf {
    let home = tempdir("settings-home");
    std::fs::write(home.join("execution.json"), switches).unwrap();
    home
}

#[tokio::test]
async fn ws_loopback_mounts_and_kernel_invokes_fshost_and_hostplatform() {
    let port = pick_port();
    let bearer = token("one");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost", "hostPlatform"]);
    let config = config_for(vec![("endpoint-one", record.clone())]);
    let kernel = mount_kernel(config).await;

    let root_dir = tempdir("fs-one");
    std::fs::write(root_dir.join("seed.txt"), "hello endpoint").unwrap();
    let endpoint = start_endpoint("endpoint-one", &record, vec![root_dir.clone()]);
    wait_connected(&kernel.registry, "endpoint-one").await;

    let read: Value = invoke_exported(
        &kernel.registry,
        "endpoint-one",
        "fsHost",
        "read",
        (json!({ "path": format!("{}/seed.txt", root_dir.display()) }),),
    )
    .await
    .unwrap();
    assert_eq!(bytes_of(&read["data"]), b"hello endpoint", "read: {read}");

    let work = tempdir("exec-one");
    let spawn: Value = invoke_exported(
        &kernel.registry,
        "endpoint-one",
        "hostPlatform",
        "spawn",
        (
            json!({
                "taskId": "write-marker",
                "command": "printf kernel-was-here > marker.txt",
                "cwd": work.to_string_lossy(),
                "workspace": work.to_string_lossy(),
                "roots": [work.to_string_lossy()],
                "outputDir": work.to_string_lossy(),
                "confine": "none"
            }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(spawn["taskId"], "write-marker");
    let waited: Value = kernel
        .registry
        .invoke(
            "endpoint-one",
            "hostPlatform",
            "wait",
            (
                json!({ "taskId": "write-marker", "timeoutMs": 10_000 }),
                never_cancelled(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(waited["exitCode"], json!(0), "wait: {waited}");
    assert_eq!(
        std::fs::read_to_string(work.join("marker.txt")).unwrap(),
        "kernel-was-here"
    );

    endpoint.shutdown().await;
    kernel.shutdown().await;
}

async fn invoke_exported<T>(
    registry: &EndpointRegistry,
    endpoint: &str,
    service: &str,
    method: &str,
    args: impl serde::Serialize,
) -> Result<T, dim_app_server::endpoint::registry::EndpointError>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    tokio::time::timeout(TIMEOUT, registry.invoke(endpoint, service, method, args))
        .await
        .expect("the invoke never settled")
}

fn bytes_of(value: &Value) -> Vec<u8> {
    if let Some(text) = value.as_str() {
        use base64::Engine;
        return base64::engine::general_purpose::STANDARD
            .decode(text)
            .unwrap();
    }
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .map(|item| item.as_u64().unwrap() as u8)
            .collect();
    }
    panic!("bytes neither text nor array: {value}");
}

fn never_cancelled() -> rutis_bridge::session::Dynamic {
    rutis_bridge::session::Dynamic(rutis_bridge::session::Value::callback(|_| {
        Ok(rutis_bridge::session::Value::cancellable_future(async {
            std::future::pending::<()>().await;
            #[allow(
                unreachable_code,
                reason = "pending never resolves, but the cancellable future still needs a result type"
            )]
            Ok(rutis_bridge::session::Value::Undefined)
        }))
    }))
}

#[tokio::test]
async fn wss_and_mtls_validate_credentials() {
    tracing_log();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/endpoint_tls");
    let tls = dim_app_server::endpoint::config::TlsConfig {
        certificate: Some(fixtures.join("server.pem")),
        private_key: Some(fixtures.join("server-key.pem")),
        ca: Some(fixtures.join("ca.pem")),
        system_roots: Some(false),
    };

    let port = pick_port();
    let bearer = token("wss");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut record = record_dial_in(listen, &bearer, &["fsHost"]);
    if let LinkDirection::EndpointConnects(dial_in) = &mut record.link {
        dial_in.tls = Some(tls.clone());
    }
    let config = config_for(vec![("endpoint-tls", record.clone())]);
    let kernel = mount_kernel(config).await;
    let root_dir = tempdir("fs-tls");
    let endpoint = start_endpoint("endpoint-tls", &record, vec![root_dir]);
    wait_connected(&kernel.registry, "endpoint-tls").await;

    let wrong = rutis_bridge::websocket::dial(
        &format!("wss://127.0.0.1:{port}/rutis"),
        "rutis.5",
        Some(&rutis_bridge::websocket::Credential::Bearer(token("wrong"))),
        &rutis_bridge::websocket::Trust::only(std::fs::read(fixtures.join("ca.pem")).unwrap()),
        &rutis_bridge::websocket::Limits::default(),
    )
    .await;
    assert!(wrong.is_err(), "a wrong bearer token was admitted");
    let wrong_ca = rutis_bridge::websocket::dial(
        &format!("wss://127.0.0.1:{port}/rutis"),
        "rutis.5",
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
        &rutis_bridge::websocket::Trust::only(std::fs::read(fixtures.join("ca2.pem")).unwrap()),
        &rutis_bridge::websocket::Limits::default(),
    )
    .await;
    assert!(wrong_ca.is_err(), "the wrong CA verified the listener");

    let mtls_port = pick_port();
    let mtls_listen: SocketAddr = format!("127.0.0.1:{mtls_port}").parse().unwrap();
    let client_der = pem_first_certificate(&std::fs::read(fixtures.join("client.pem")).unwrap());
    use sha2::Digest;
    let fingerprint = sha2::Sha256::digest(&client_der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let mtls_record = EndpointRecord {
        link: LinkDirection::EndpointConnects(EndpointDialIn {
            listen: mtls_listen.to_string(),
            tls: Some(tls),
            credentials: Some(Credentials::CertificateFingerprint(fingerprint)),
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let mtls_config = config_for(vec![("endpoint-mtls", mtls_record.clone())]);
    let kernel2 = mount_kernel(mtls_config).await;
    let root_dir2 = tempdir("fs-mtls");
    let endpoint2 = start_endpoint_with_certificate(
        "endpoint-mtls",
        &mtls_record,
        vec![root_dir2],
        Some((
            &fixtures.join("client.pem"),
            &fixtures.join("client-key.pem"),
        )),
    );
    wait_connected(&kernel2.registry, "endpoint-mtls").await;

    let no_cert = rutis_bridge::websocket::dial(
        &format!("wss://127.0.0.1:{mtls_port}/rutis"),
        "rutis.5",
        None,
        &rutis_bridge::websocket::Trust::only(std::fs::read(fixtures.join("ca.pem")).unwrap()),
        &rutis_bridge::websocket::Limits::default(),
    )
    .await;
    assert!(no_cert.is_err(), "a certificate-less dial was admitted");

    endpoint.shutdown().await;
    endpoint2.shutdown().await;
    kernel.shutdown().await;
    kernel2.shutdown().await;
}

fn pem_first_certificate(pem: &[u8]) -> Vec<u8> {
    let text = String::from_utf8(pem.to_vec()).unwrap();
    let body = text
        .split("-----BEGIN CERTIFICATE-----")
        .nth(1)
        .and_then(|rest| rest.split("-----END CERTIFICATE-----").next())
        .unwrap();
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(
            body.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>(),
        )
        .unwrap()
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

#[tokio::test]
#[cfg(unix)]
async fn revoke_cuts_link_fails_calls_and_kills_process_trees() {
    tracing_log();
    let port = pick_port();
    let bearer = token("revoke");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["hostPlatform"]);
    let config = config_for(vec![("endpoint-revoke", record.clone())]);
    let kernel = mount_kernel(config).await;

    let endpoint = start_endpoint("endpoint-revoke", &record, vec![]);
    wait_connected(&kernel.registry, "endpoint-revoke").await;

    let work = tempdir("exec-revoke");
    let tree = spawnable_process_tree(&work);
    let spawn: Value = invoke_exported(
        &kernel.registry,
        "endpoint-revoke",
        "hostPlatform",
        "spawn",
        (
            json!({
                "taskId": "sleeper",
                "command": format!("sh {}", tree.script),
                "cwd": work.to_string_lossy(),
                "workspace": work.to_string_lossy(),
                "roots": [work.to_string_lossy()],
                "outputDir": work.to_string_lossy(),
                "confine": "none"
            }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(spawn["taskId"], "sleeper");

    wait_tree_present(&tree, "the revoke test's sleeper").await;

    let registry = kernel.registry.clone();
    let waiting = tokio::spawn(async move {
        let reply: Result<Value, _> = registry
            .invoke(
                "endpoint-revoke",
                "hostPlatform",
                "wait",
                (
                    json!({ "taskId": "sleeper", "timeoutMs": 120_000 }),
                    never_cancelled(),
                ),
            )
            .await;
        reply
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    let retired = kernel
        .registry
        .revoke("endpoint-revoke", "enrollment withdrawn")
        .await
        .unwrap();
    assert!(retired, "a live connection was registered");

    let reply = tokio::time::timeout(TIMEOUT, waiting)
        .await
        .expect("the in-flight wait never settled")
        .unwrap();
    assert!(reply.is_err(), "the in-flight wait must fail: {reply:?}");

    wait_disconnected(&kernel.registry, "endpoint-revoke").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        kernel
            .registry
            .statuses()
            .iter()
            .all(|status| status.endpoint != "endpoint-revoke"
                || status.status != ConnectionStatus::Connected),
        "a revoked endpoint reconnected"
    );
    let after: Result<Value, _> = kernel
        .registry
        .invoke("endpoint-revoke", "hostPlatform", "info", json!([]))
        .await;
    assert!(after.is_err(), "a revoked endpoint answered: {after:?}");

    wait_tree_gone(&tree, "the sleeper survived the revoke").await;

    assert!(
        endpoint.shutdown().await,
        "the endpoint host did not stop cleanly after the revoke"
    );
    kernel.shutdown().await;
}

#[cfg(unix)]
struct ProcessTree {
    shell_pid_file: std::path::PathBuf,
    child_pid_file: std::path::PathBuf,
    script: String,
}

#[cfg(unix)]
impl ProcessTree {
    fn shell_alive(&self) -> bool {
        pid_file_alive(&self.shell_pid_file) != Some(false)
    }

    fn child_alive(&self) -> bool {
        pid_file_alive(&self.child_pid_file) != Some(false)
    }

    fn evidence(&self) -> String {
        let pid_state = |file: &Path| match pid_file_alive(file) {
            Some(true) => "alive".to_owned(),
            Some(false) => "dead".to_owned(),
            None => "no pid file".to_owned(),
        };
        let mut output = String::new();
        if let Some(dir) = Path::new(&self.script).parent()
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            let mut logs: Vec<String> = entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".log"))
                .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
                .collect();
            logs.sort();
            output = logs.join("; ");
        }
        if output.is_empty() {
            output = "<no output log>".into();
        }
        format!(
            "shell {}, child {}, spawn output: {}",
            pid_state(&self.shell_pid_file),
            pid_state(&self.child_pid_file),
            output.trim()
        )
    }
}

#[cfg(unix)]
fn process_tree(dir: &Path, trap_term: bool) -> ProcessTree {
    let nonce = uuid::Uuid::new_v4().simple();
    let shell_pid_file = dir.join(format!("shell-pid-{nonce}"));
    let child_pid_file = dir.join(format!("child-pid-{nonce}"));
    let fifo = dir.join(format!("fifo-{nonce}"));
    let child_stderr = dir.join(format!("child-stderr-{nonce}.log"));
    let child_script = dir.join(format!("child-{nonce}.sh"));
    std::fs::write(
        &child_script,
        format!(
            "set -e\nmkfifo {}\nexec 3<>{}\necho $$ > {}\nread junk <&3\n",
            fifo.display(),
            fifo.display(),
            child_pid_file.display()
        ),
    )
    .unwrap();
    let script = dir.join(format!("sleeper-{nonce}.sh"));
    let trap = if trap_term { "trap '' TERM\n" } else { "" };
    std::fs::write(
        &script,
        format!(
            "{trap}echo $$ > {}\nsh {} 2>{} &\nwait\n",
            shell_pid_file.display(),
            child_script.display(),
            child_stderr.display()
        ),
    )
    .unwrap();
    ProcessTree {
        shell_pid_file,
        child_pid_file,
        script: script.to_string_lossy().into_owned(),
    }
}

#[cfg(unix)]
fn spawnable_process_tree(dir: &Path) -> ProcessTree {
    process_tree(dir, false)
}

#[cfg(unix)]
fn slow_process_tree(dir: &Path) -> ProcessTree {
    process_tree(dir, true)
}

#[cfg(unix)]
fn pid_file_alive(pid_file: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(pid_file).ok()?;
    if !text.ends_with('\n') {
        return None;
    }
    let pid: libc::pid_t = text.trim().parse().ok()?;
    Some(pid_alive(pid))
}

#[cfg(unix)]
fn pid_alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 probes existence without delivering a signal.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some(rest) = stat.rsplit_once(") ").map(|(_, tail)| tail)
        && (rest.starts_with('Z') || rest.starts_with('X'))
    {
        return false;
    }
    true
}

#[cfg(unix)]
fn process_tree_present(tree: &ProcessTree) -> bool {
    pid_file_alive(&tree.shell_pid_file) == Some(true)
        && pid_file_alive(&tree.child_pid_file) == Some(true)
}

#[cfg(unix)]
async fn wait_tree_present(tree: &ProcessTree, what: &str) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if process_tree_present(tree) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{what}: the process tree never started ({})",
            tree.evidence()
        )
    });
}

#[cfg(unix)]
async fn wait_tree_gone(tree: &ProcessTree, what: &str) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if !tree.shell_alive() && !tree.child_alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{what}: the process tree survived (shell={}, child={})",
            tree.shell_alive(),
            tree.child_alive()
        )
    });
}

#[tokio::test]
async fn concurrent_endpoints_on_one_host_stay_isolated() {
    let port_a = pick_port();
    let port_b = pick_port();
    let bearer_a = token("iso-a");
    let bearer_b = token("iso-b");
    let record_a = record_dial_in(
        format!("127.0.0.1:{port_a}").parse().unwrap(),
        &bearer_a,
        &["fsHost", "hostPlatform"],
    );
    let record_b = record_dial_in(
        format!("127.0.0.1:{port_b}").parse().unwrap(),
        &bearer_b,
        &["fsHost", "hostPlatform"],
    );
    let config = config_for(vec![
        ("endpoint-iso-a", record_a.clone()),
        ("endpoint-iso-b", record_b.clone()),
    ]);
    let kernel = mount_kernel(config).await;

    let roots_a = tempdir("iso-a");
    let roots_b = tempdir("iso-b");
    std::fs::write(roots_a.join("which.txt"), "alpha").unwrap();
    std::fs::write(roots_b.join("which.txt"), "bravo").unwrap();
    let endpoint_a = start_endpoint("endpoint-iso-a", &record_a, vec![roots_a.clone()]);
    let endpoint_b = start_endpoint("endpoint-iso-b", &record_b, vec![roots_b.clone()]);
    wait_connected(&kernel.registry, "endpoint-iso-a").await;
    wait_connected(&kernel.registry, "endpoint-iso-b").await;

    for (endpoint, roots, expected) in [
        ("endpoint-iso-a", &roots_a, b"alpha".as_slice()),
        ("endpoint-iso-b", &roots_b, b"bravo".as_slice()),
    ] {
        let read: Value = invoke_exported(
            &kernel.registry,
            endpoint,
            "fsHost",
            "read",
            (json!({ "path": format!("{}/which.txt", roots.display()) }),),
        )
        .await
        .unwrap();
        assert_eq!(bytes_of(&read["data"]), expected, "{endpoint}: {read}");
    }
    let crossed: Result<Value, _> = kernel
        .registry
        .invoke(
            "endpoint-iso-a",
            "fsHost",
            "read",
            (json!({ "path": format!("{}/which.txt", roots_b.display()) }),),
        )
        .await;
    assert!(
        crossed.is_err() || crossed.unwrap()["data"].is_null(),
        "endpoint-iso-a served another endpoint's tree"
    );
    let mut dirs = std::collections::HashMap::new();
    for endpoint in ["endpoint-iso-a", "endpoint-iso-b"] {
        let work = tempdir("exec-iso");
        dirs.insert(endpoint, work.clone());
        let spawn: Value = invoke_exported(
            &kernel.registry,
            endpoint,
            "hostPlatform",
            "spawn",
            (
                json!({
                    "taskId": format!("iso-{endpoint}"),
                    "command": format!("printf {endpoint} > marked.txt"),
                    "cwd": work.to_string_lossy(),
                    "workspace": work.to_string_lossy(),
                    "roots": [work.to_string_lossy()],
                    "outputDir": work.to_string_lossy(),
                    "confine": "none"
                }),
                never_cancelled(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(spawn["taskId"], json!(format!("iso-{endpoint}")));
        let waited: Value = invoke_exported(
            &kernel.registry,
            endpoint,
            "hostPlatform",
            "wait",
            (
                json!({ "taskId": format!("iso-{endpoint}") }),
                never_cancelled(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(waited["exitCode"], json!(0), "wait: {waited}");
    }
    for (endpoint, work) in &dirs {
        assert_eq!(
            std::fs::read_to_string(work.join("marked.txt")).unwrap(),
            *endpoint,
            "{endpoint}'s command did not run on its own host"
        );
    }

    endpoint_a.shutdown().await;
    endpoint_b.shutdown().await;
    kernel.shutdown().await;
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

#[tokio::test]
#[cfg(unix)]
async fn reconnect_increments_generation() {
    let port = pick_port();
    let bearer = token("gen");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["fsHost", "hostPlatform"]);
    let config = config_for(vec![("endpoint-gen", record.clone())]);
    let kernel = mount_kernel(config).await;

    let first = start_endpoint("endpoint-gen", &record, vec![]);
    wait_connected(&kernel.registry, "endpoint-gen").await;
    let generation_of = |registry: &EndpointRegistry| {
        registry
            .statuses()
            .iter()
            .find(|status| status.endpoint == "endpoint-gen")
            .and_then(|status| status.generation)
    };
    let first_generation = generation_of(&kernel.registry).expect("a live generation");
    assert!(first_generation >= 1);

    let work = tempdir("exec-gen");
    let tree = spawnable_process_tree(&work);
    let spawn: Value = invoke_exported(
        &kernel.registry,
        "endpoint-gen",
        "hostPlatform",
        "spawn",
        (
            json!({
                "taskId": "gen-sleeper",
                "command": format!("sh {}", tree.script),
                "cwd": work.to_string_lossy(),
                "workspace": work.to_string_lossy(),
                "roots": [work.to_string_lossy()],
                "outputDir": work.to_string_lossy(),
                "confine": "none"
            }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(spawn["taskId"], "gen-sleeper");

    wait_tree_present(&tree, "the superseded generation's sleeper").await;

    let second = start_endpoint("endpoint-gen", &record, vec![]);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if generation_of(&kernel.registry).is_some_and(|g| g > first_generation) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the replacement connection never registered");

    wait_tree_gone(&tree, "the superseded generation's sleeper survived").await;

    first.shutdown().await;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let connected = kernel.registry.statuses().iter().any(|status| {
                status.endpoint == "endpoint-gen" && status.status == ConnectionStatus::Connected
            });
            if connected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("the surviving host never settled");
    let settled = generation_of(&kernel.registry).expect("a settled generation");
    assert!(
        settled > first_generation,
        "generation {settled} did not pass {first_generation}"
    );

    second.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test]
async fn kernel_dial_out_reaches_a_listening_endpoint() {
    let port = pick_port();
    let bearer = token("out");
    let dial = format!("ws://127.0.0.1:{port}/rutis");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial,
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer)),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let config = config_for(vec![("endpoint-out", record.clone())]);
    let kernel = mount_kernel(config).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        kernel
            .registry
            .statuses()
            .iter()
            .all(|status| status.endpoint != "endpoint-out"
                || status.status != ConnectionStatus::Connected),
        "connected before the endpoint listened"
    );

    let roots = tempdir("fs-out");
    std::fs::write(roots.join("seed.txt"), "dialed out").unwrap();
    let endpoint = start_endpoint("endpoint-out", &record, vec![roots.clone()]);
    wait_connected(&kernel.registry, "endpoint-out").await;

    let read: Value = invoke_exported(
        &kernel.registry,
        "endpoint-out",
        "fsHost",
        "read",
        (json!({ "path": format!("{}/seed.txt", roots.display()) }),),
    )
    .await
    .unwrap();
    assert_eq!(bytes_of(&read["data"]), b"dialed out", "read: {read}");

    endpoint.shutdown().await;
    wait_disconnected(&kernel.registry, "endpoint-out").await;
    let endpoint2 = start_endpoint("endpoint-out", &record, vec![roots.clone()]);
    wait_connected(&kernel.registry, "endpoint-out").await;
    let read2: Value = invoke_exported(
        &kernel.registry,
        "endpoint-out",
        "fsHost",
        "read",
        (json!({ "path": format!("{}/seed.txt", roots.display()) }),),
    )
    .await
    .unwrap();
    assert_eq!(bytes_of(&read2["data"]), b"dialed out", "re-read: {read2}");

    endpoint2.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test]
#[cfg(unix)]
async fn stopping_the_endpoint_host_kills_its_generations_processes() {
    let port = pick_port();
    let bearer = token("stop");
    let dial = format!("ws://127.0.0.1:{port}/rutis");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial,
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer)),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned(), "hostPlatform".to_owned()],
    };
    let config = config_for(vec![("endpoint-stop", record.clone())]);
    let kernel = mount_kernel(config).await;
    let endpoint = start_endpoint("endpoint-stop", &record, vec![]);
    wait_connected(&kernel.registry, "endpoint-stop").await;

    let work = tempdir("exec-stop");
    let tree = slow_process_tree(&work);
    let spawn: Value = invoke_exported(
        &kernel.registry,
        "endpoint-stop",
        "hostPlatform",
        "spawn",
        (
            json!({
                "taskId": "stop-sleeper",
                "command": format!("sh {}", tree.script),
                "cwd": work.to_string_lossy(),
                "workspace": work.to_string_lossy(),
                "roots": [work.to_string_lossy()],
                "outputDir": work.to_string_lossy(),
                "confine": "none"
            }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(spawn["taskId"], "stop-sleeper");
    wait_tree_present(&tree, "the listener generation's sleeper").await;

    assert!(
        endpoint.shutdown().await,
        "the endpoint host did not stop cleanly"
    );
    let shell_alive = tree.shell_alive();
    let child_alive = tree.child_alive();
    assert!(
        !shell_alive && !child_alive,
        "the host returned with its generation's process tree alive (shell={shell_alive}, child={child_alive})"
    );

    kernel.shutdown().await;
}

#[tokio::test]
#[cfg(unix)]
async fn stopping_the_endpoint_host_waits_for_superseded_generations() {
    tracing_log();
    let port = pick_port();
    let bearer = token("stop-superseded");
    let dial = format!("ws://127.0.0.1:{port}/rutis");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: dial.clone(),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig {
                base_ms: Some(10_000),
                max_ms: Some(30_000),
            },
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned(), "hostPlatform".to_owned()],
    };
    let config = config_for(vec![("endpoint-stop-superseded", record.clone())]);
    let kernel = mount_kernel(config).await;
    let endpoint = start_endpoint("endpoint-stop-superseded", &record, vec![]);
    wait_connected(&kernel.registry, "endpoint-stop-superseded").await;

    let work = tempdir("exec-stop-superseded");
    let tree = slow_process_tree(&work);
    let spawn: Value = invoke_exported(
        &kernel.registry,
        "endpoint-stop-superseded",
        "hostPlatform",
        "spawn",
        (
            json!({
                "taskId": "superseded-sleeper",
                "command": format!("sh {}", tree.script),
                "cwd": work.to_string_lossy(),
                "workspace": work.to_string_lossy(),
                "roots": [work.to_string_lossy()],
                "outputDir": work.to_string_lossy(),
                "confine": "none"
            }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(spawn["taskId"], "superseded-sleeper");
    wait_tree_present(&tree, "generation A's slow sleeper").await;

    let mut replacement = WireProbe::dial_as_kernel(
        KERNEL_ID,
        &dial,
        Some(&rutis_bridge::websocket::Credential::Bearer(bearer)),
    )
    .await;
    replacement.send_hello();
    replacement.send_service_offers();
    replacement
        .announced("hostPlatform", Duration::from_secs(8))
        .await
        .expect("replacement generation never announced hostPlatform");
    wait_disconnected(&kernel.registry, "endpoint-stop-superseded").await;

    assert!(
        process_tree_present(&tree),
        "generation A's slow sleeper vanished before the host stopped"
    );

    assert!(
        endpoint.shutdown().await,
        "the endpoint host did not stop cleanly"
    );
    let shell_alive = tree.shell_alive();
    let child_alive = tree.child_alive();
    assert!(
        !shell_alive && !child_alive,
        "host returned with superseded tree alive (shell={shell_alive}, child={child_alive})"
    );

    replacement.close();
    kernel.shutdown().await;
}

#[tokio::test]
async fn the_host_production_entry_refuses_plaintext_and_missing_credentials() {
    let dir = tempdir("production-refusal");
    let plaintext = EndpointRecord {
        link: LinkDirection::EndpointConnects(EndpointDialIn {
            listen: "127.0.0.1:9999".to_owned(),
            tls: None,
            credentials: Some(Credentials::BearerToken(token("production-refusal"))),
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let error = match EndpointHostConfig::from_enrollment(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &plaintext,
        vec![dir.clone()],
        None,
    ) {
        Ok(_) => panic!("the production host entry accepted a plaintext listener"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("encrypted"),
        "the plaintext refusal must name encryption: {error}"
    );

    let missing = EndpointRecord {
        link: LinkDirection::EndpointConnects(EndpointDialIn {
            listen: "127.0.0.1:9999".to_owned(),
            tls: Some(dim_app_server::endpoint::config::TlsConfig {
                certificate: Some(dir.join("server.pem")),
                private_key: Some(dir.join("server-key.pem")),
                ..Default::default()
            }),
            credentials: None,
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let error = match EndpointHostConfig::from_enrollment(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &missing,
        vec![dir.clone()],
        None,
    ) {
        Ok(_) => panic!("the production host entry accepted a listener without credentials"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("credential"),
        "the missing-credentials refusal must name credential: {error}"
    );

    let plaintext_dial = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: "ws://127.0.0.1:9997/rutis".to_owned(),
            tls: None,
            credentials: Some(Credentials::BearerToken(token("production-refusal"))),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let error = match EndpointHostConfig::from_enrollment(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &plaintext_dial,
        vec![dir.clone()],
        None,
    ) {
        Ok(_) => panic!("the production host entry accepted a ws:// dial"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("wss"),
        "the ws refusal must name wss: {error}"
    );

    let dial_without_credentials = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: "wss://127.0.0.1:9997/rutis".to_owned(),
            tls: Some(dim_app_server::endpoint::config::TlsConfig {
                certificate: Some(dir.join("server.pem")),
                private_key: Some(dir.join("server-key.pem")),
                ..Default::default()
            }),
            credentials: None,
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let error = match EndpointHostConfig::from_enrollment(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &dial_without_credentials,
        Vec::new(),
        None,
    ) {
        Ok(_) => {
            panic!("the production host entry accepted a listener without the kernel credential")
        }
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("credential"),
        "the missing-credentials refusal must name credential: {error}"
    );

    let wss_without_tls = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: "wss://127.0.0.1:9997/rutis".to_owned(),
            tls: None,
            credentials: Some(Credentials::BearerToken(token("production-refusal"))),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let error = match EndpointHostConfig::from_enrollment(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &wss_without_tls,
        Vec::new(),
        None,
    ) {
        Ok(_) => panic!("the production host entry accepted a wss dial without tls"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("tls"),
        "the wss-without-tls refusal must name tls: {error}"
    );

    let short_bearer = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: "wss://127.0.0.1:9997/rutis".to_owned(),
            tls: Some(dim_app_server::endpoint::config::TlsConfig {
                certificate: Some(dir.join("server.pem")),
                private_key: Some(dir.join("server-key.pem")),
                ..Default::default()
            }),
            credentials: Some(Credentials::BearerToken("short".to_owned())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["fsHost".to_owned()],
    };
    let error = match EndpointHostConfig::from_enrollment(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &short_bearer,
        Vec::new(),
        None,
    ) {
        Ok(_) => panic!("the production host entry accepted a short bearer token"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("bearer"),
        "the short-bearer refusal must name the bearer token: {error}"
    );

    let testing = EndpointHostConfig::from_enrollment_for_testing(
        "endpoint-plain",
        PeerId::new(KERNEL_ID).unwrap(),
        &plaintext_dial,
        Vec::new(),
        None,
    );
    if testing.is_err() {
        panic!("the testing host entry keeps accepting plaintext links");
    }
}

#[tokio::test]
async fn admission_is_scoped_to_the_enrolled_listener() {
    let port_a = pick_port();
    let port_b = pick_port();
    let bearer_a = token("scope-a");
    let bearer_b = token("scope-b");
    let record_a = record_dial_in(
        format!("127.0.0.1:{port_a}").parse().unwrap(),
        &bearer_a,
        &["fsHost"],
    );
    let record_b = record_dial_in(
        format!("127.0.0.1:{port_b}").parse().unwrap(),
        &bearer_b,
        &["fsHost"],
    );
    let config = config_for(vec![
        ("endpoint-scope-a", record_a.clone()),
        ("endpoint-scope-b", record_b.clone()),
    ]);
    let kernel = mount_kernel(config).await;

    let crossed = rutis_bridge::websocket::dial(
        &format!("ws://127.0.0.1:{port_a}/rutis"),
        "rutis.5",
        Some(&rutis_bridge::websocket::Credential::Bearer(
            bearer_b.clone(),
        )),
        &rutis_bridge::websocket::Trust::default(),
        &rutis_bridge::websocket::Limits::default(),
    )
    .await;
    assert!(
        crossed.is_err(),
        "endpoint-scope-b's credential was admitted on endpoint-scope-a's listener"
    );
    let own = start_endpoint("endpoint-scope-a", &record_a, vec![]);
    wait_connected(&kernel.registry, "endpoint-scope-a").await;

    own.shutdown().await;
    kernel.shutdown().await;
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

    fn accepted_as_kernel(kernel_id: &str, channel: rutis_bridge::channel::Channel) -> Self {
        Self::from_channel(kernel_id, channel)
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

    fn write_batch(&self, frames: &[serde_json::Value]) -> Result<(), String> {
        let mut guard = self.sender.lock().unwrap();
        for frame in frames {
            guard
                .send(&serde_json::to_vec(frame).unwrap())
                .map_err(|error| format!("the write failed: {error}"))?;
        }
        Ok(())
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

    fn send_call_with_args(
        &self,
        reference: u64,
        args: Vec<serde_json::Value>,
    ) -> (String, Result<(), String>) {
        let id = self.invoke_id();
        let written = self.write(json!({
            "op": "call",
            "id": id,
            "path": [],
            "reference": reference,
            "args": {"type": "list", "value": args}
        }));
        (id, written)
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

    fn announced_method_reference(frame: &Frame, name: &str, method: &str) -> Option<u64> {
        if frame.get("op").and_then(|op| op.as_str()) != Some("invoke")
            || frame.get("method").and_then(|m| m.as_str()) != Some("services.announce")
        {
            return None;
        }
        let list = frame.pointer("/args/value")?.as_array()?;
        for entry in list {
            if entry.pointer("/value/name/value") != Some(&json!(name)) {
                continue;
            }
            if let Some(reference) = entry
                .pointer("/value/service/value")
                .and_then(|methods| methods.get(method))
                .and_then(|m| m.pointer("/value/id"))
                .and_then(|id| id.as_u64())
            {
                return Some(reference);
            }
        }
        None
    }

    fn announces(frame: &Frame, name: &str) -> bool {
        frame.get("op").and_then(|op| op.as_str()) == Some("invoke")
            && frame.get("method").and_then(|m| m.as_str()) == Some("services.announce")
            && frame
                .pointer("/args/value")
                .and_then(|list| list.as_array())
                .is_some_and(|list| {
                    list.iter().any(|entry| {
                        entry
                            .pointer("/value/name/value")
                            .is_some_and(|n| n == &json!(name))
                    })
                })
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

    async fn announced(&mut self, name: &str, within: Duration) -> Option<Frame> {
        let wanted = name.to_owned();
        self.read_until(within, true, move |frame| Self::announces(frame, &wanted))
            .await
    }
}

struct ProbeKernel {
    addr: SocketAddr,
    accept_rx: tokio::sync::mpsc::UnboundedReceiver<rutis_bridge::channel::Channel>,
    _listener: rutis_bridge::websocket::Listener,
}

fn start_probe_kernel(bearer: &str) -> ProbeKernel {
    let config = rutis_bridge::websocket::ListenerConfig::new(
        "probe-kernel",
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
    );
    let (accept_tx, accept_rx) = tokio::sync::mpsc::unbounded_channel();
    let expected = bearer.to_owned();
    let listener = rutis_bridge::websocket::listen(
        &config,
        &rutis_bridge::websocket::Limits::default(),
        Arc::new(move |upgrade| {
            if upgrade.bearer != Some(expected.as_str()) {
                return Err(rutis_bridge::websocket::Refused::Forbidden(
                    "the probe kernel admits exactly one bearer".into(),
                ));
            }
            let accept_tx = accept_tx.clone();
            Ok(rutis_bridge::websocket::Admitted {
                protocol: "rutis.5".into(),
                deliver: Box::new(move |channel| {
                    let _ = accept_tx.send(channel);
                }),
            })
        }),
    )
    .expect("the probe kernel listener must bind");
    let addr = listener.local_addr();
    ProbeKernel {
        addr,
        accept_rx,
        _listener: listener,
    }
}

impl ProbeKernel {
    async fn accept(&mut self, within: Duration) -> rutis_bridge::channel::Channel {
        tokio::time::timeout(within, self.accept_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("no connection reached the probe kernel in {within:?}"))
            .expect("the probe kernel stopped accepting")
    }

    async fn accept_in(&mut self, within: Duration) -> Option<tokio::time::Instant> {
        match tokio::time::timeout(within, self.accept_rx.recv()).await {
            Ok(Some(_channel)) => Some(tokio::time::Instant::now()),
            _ => None,
        }
    }

    fn url(&self) -> String {
        format!("ws://{}/rutis", self.addr)
    }
}

#[tokio::test]
async fn mid_admission_connections_die_with_the_host() {
    tracing_log();
    let port = pick_port();
    let bearer = token("midadmission");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: format!("ws://127.0.0.1:{port}/rutis"),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec![],
    };
    let endpoint = start_endpoint("endpoint-mid", &record, vec![]);

    let mut probe = tokio::time::timeout(TIMEOUT, async {
        loop {
            let dial = rutis_bridge::websocket::dial(
                &format!("ws://127.0.0.1:{port}/rutis"),
                "rutis.5",
                Some(&rutis_bridge::websocket::Credential::Bearer(bearer.clone())),
                &rutis_bridge::websocket::Trust::default(),
                &rutis_bridge::websocket::Limits::default(),
            )
            .await;
            match dial {
                Ok(channel) => {
                    break WireProbe::accepted_as_kernel(KERNEL_ID, channel);
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(30)).await,
            }
        }
    })
    .await
    .expect("the endpoint listener never came up");

    let hello = probe
        .read_until(Duration::from_secs(5), false, |frame| {
            frame.get("op").and_then(|op| op.as_str()) == Some("hello")
        })
        .await
        .expect("the endpoint generation never greeted");
    assert_eq!(
        hello.get("endpoint").and_then(|id| id.as_str()),
        Some("endpoint-mid")
    );

    assert!(
        endpoint.shutdown().await,
        "the endpoint host did not stop cleanly"
    );

    let written = probe.write_batch(&[
        probe.hello(),
        json!({
            "op": "invoke",
            "id": format!("{KERNEL_ID}:99"),
            "path": [],
            "target": "no-such-target",
            "method": "no-such-method",
            "args": {"type": "list", "value": []}
        }),
    ]);
    let survived = if written.is_ok() {
        probe
            .read_until(Duration::from_secs(4), true, |frame| {
                frame.get("op").and_then(|op| op.as_str()) == Some("throw")
                    || (frame.get("op").and_then(|op| op.as_str()) == Some("invoke")
                        && frame.get("method").and_then(|method| method.as_str())
                            == Some("link.offers"))
            })
            .await
    } else {
        None
    };
    assert!(
        survived.is_none(),
        "a mid-admission connection outlived its host: {survived:?}"
    );
    probe.close();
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
async fn kernel_connects_binds_a_dns_name_by_its_port() {
    tracing_log();
    let port = pick_port();
    let bearer = token("dnsname");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: format!("ws://localhost:{port}/rutis"),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["hostPlatform".to_owned()],
    };
    let endpoint = start_endpoint("endpoint-dns", &record, vec![]);

    let config = config_for(vec![("endpoint-dns", record)]);
    let kernel = mount_kernel(config).await;
    wait_connected(&kernel.registry, "endpoint-dns").await;

    let info: Value = invoke_exported(
        &kernel.registry,
        "endpoint-dns",
        "hostPlatform",
        "info",
        json!([]),
    )
    .await
    .unwrap();
    assert!(
        info.get("os").is_some(),
        "hostPlatform did not answer over the dns-named link: {info:?}"
    );

    endpoint.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test]
async fn kernel_connects_ignores_the_query_in_the_dial_path() {
    tracing_log();
    let port = pick_port();
    let bearer = token("query");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: format!("ws://127.0.0.1:{port}/rutis?enrollment=v1"),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer)),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["hostPlatform".to_owned()],
    };
    let endpoint = start_endpoint("endpoint-query", &record, vec![]);

    let config = config_for(vec![("endpoint-query", record)]);
    let kernel = mount_kernel(config).await;
    wait_connected(&kernel.registry, "endpoint-query").await;

    let info: Value = invoke_exported(
        &kernel.registry,
        "endpoint-query",
        "hostPlatform",
        "info",
        json!([]),
    )
    .await
    .unwrap();
    assert!(
        info.get("os").is_some(),
        "hostPlatform did not answer over the query-carrying link: {info:?}"
    );

    endpoint.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test]
async fn kernel_connects_accepts_query_without_explicit_path() {
    tracing_log();
    let port = pick_port();
    let bearer = token("query-no-path");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: "ws://127.0.0.1:5010?mode=local".to_owned(),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer)),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["hostPlatform".to_owned()],
    };
    let mut host_config = EndpointHostConfig::from_enrollment_for_testing(
        "endpoint-query-root",
        PeerId::new(KERNEL_ID).unwrap(),
        &record,
        vec![],
        None,
    )
    .unwrap_or_else(|error| panic!("query-only dial URL failed enrollment parsing: {error}"));
    let bind: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    assert_eq!(
        host_config.listen_path(),
        Some("/"),
        "query-only dial URL must serve the root path"
    );
    host_config
        .override_listen_bind(bind)
        .expect("the enrollment is kernelConnects");
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let host = tokio::spawn(async move { run_endpoint_host(host_config, stopping).await });

    let mut dialing = record.clone();
    if let LinkDirection::KernelConnects(dial_out) = &mut dialing.link {
        dial_out.dial = format!("ws://127.0.0.1:{port}?mode=local");
    }
    let config = config_for(vec![("endpoint-query-root", dialing)]);
    let kernel = mount_kernel(config).await;
    wait_connected(&kernel.registry, "endpoint-query-root").await;

    let info: Value = invoke_exported(
        &kernel.registry,
        "endpoint-query-root",
        "hostPlatform",
        "info",
        json!([]),
    )
    .await
    .unwrap();
    assert!(
        info.get("os").is_some(),
        "hostPlatform did not answer over the query-only root link: {info:?}"
    );

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(15), host)
        .await
        .expect("the endpoint host never returned")
        .expect("the endpoint host task panicked")
        .expect("the endpoint host failed");
    kernel.shutdown().await;
}

#[tokio::test]
async fn a_listen_override_needs_no_resolution_of_the_enrollment_name() {
    tracing_log();
    let port = pick_port();
    let bearer = token("override");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: "ws://endpoint name only the kernel resolves:4471/rutis".to_owned(),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec!["hostPlatform".to_owned()],
    };

    let mut host_config = EndpointHostConfig::from_enrollment_for_testing(
        "endpoint-override",
        PeerId::new(KERNEL_ID).unwrap(),
        &record,
        vec![],
        None,
    )
    .unwrap_or_else(|error| {
        panic!("an unresolvable enrollment name failed configuration reading: {error}")
    });

    let bind: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    host_config
        .override_listen_bind(bind)
        .expect("the enrollment is kernelConnects");

    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let host = tokio::spawn(async move { run_endpoint_host(host_config, stopping).await });

    let mut dialing = record.clone();
    if let LinkDirection::KernelConnects(dial_out) = &mut dialing.link {
        dial_out.dial = format!("ws://127.0.0.1:{port}/rutis");
    }
    let config = config_for(vec![("endpoint-override", dialing)]);
    let kernel = mount_kernel(config).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let connected = kernel.registry.statuses().iter().any(|status| {
                status.endpoint == "endpoint-override"
                    && status.status == ConnectionStatus::Connected
            });
            if connected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the override-bound listener never connected"));

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(15), host)
        .await
        .expect("the endpoint host never returned")
        .expect("the endpoint host task panicked")
        .expect("the endpoint host failed");
    kernel.shutdown().await;
}

#[tokio::test]
async fn kernel_connects_wss_link_validates_both_roles() {
    tracing_log();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/endpoint_tls");
    let port = pick_port();
    let client_der = pem_first_certificate(&std::fs::read(fixtures.join("client.pem")).unwrap());
    use sha2::Digest;
    let fingerprint = sha2::Sha256::digest(&client_der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: format!("wss://127.0.0.1:{port}/rutis"),
            tls: Some(dim_app_server::endpoint::config::TlsConfig {
                certificate: Some(fixtures.join("server.pem")),
                private_key: Some(fixtures.join("server-key.pem")),
                ca: Some(fixtures.join("ca.pem")),
                system_roots: None,
            }),
            credentials: Some(Credentials::CertificateFingerprint(fingerprint)),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: Some(fixtures.join("client.pem")),
            client_key: Some(fixtures.join("client-key.pem")),
        }),
        exports: vec!["hostPlatform".to_owned()],
    };
    let endpoint = start_endpoint("endpoint-wss-out", &record, vec![]);
    let config = config_for(vec![("endpoint-wss-out", record)]);
    let kernel = mount_kernel(config).await;
    wait_connected(&kernel.registry, "endpoint-wss-out").await;

    let info: Value = invoke_exported(
        &kernel.registry,
        "endpoint-wss-out",
        "hostPlatform",
        "info",
        json!([]),
    )
    .await
    .unwrap();
    assert!(
        info.get("os").is_some(),
        "hostPlatform did not answer over the wss kernelConnects link: {info:?}"
    );

    endpoint.shutdown().await;
    kernel.shutdown().await;
}

struct HoneypotServer {
    port: u16,
    hits: Arc<AtomicU64>,
    _listener: std::net::TcpListener,
}

fn start_honeypot(status: u16, body: &str) -> HoneypotServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicU64::new(0));
    let served = hits.clone();
    let body = body.to_owned();
    let thread_listener = listener.try_clone().unwrap();
    std::thread::spawn(move || {
        loop {
            match thread_listener.accept() {
                Ok((mut stream, _)) => {
                    served.fetch_add(1, Ordering::SeqCst);
                    let body = body.clone();
                    std::thread::spawn(move || {
                        use std::io::{Read, Write};
                        let mut buffer = [0u8; 8192];
                        let mut read = 0;
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        while read < buffer.len() {
                            match stream.read(&mut buffer[read..]) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    read += n;
                                    if buffer[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                            }
                        }
                        let response = format!(
                            "HTTP/1.1 {status} Refused\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    HoneypotServer {
        port,
        hits,
        _listener: listener,
    }
}

#[tokio::test]
async fn refused_upgrades_never_log_the_far_end_body() {
    let log_start = captured_log().len();

    let incompatible = start_honeypot(426, "HONEYPOT-INCOMPATIBLE-upgrade-your-node");
    let retryable = start_honeypot(503, "HONEYPOT-RETRYABLE-internal-details");

    let lines_with = |needles: &[&str]| {
        let logged = captured_log();
        let delta = &logged[log_start.min(logged.len())..];
        delta
            .lines()
            .filter(|line| needles.iter().all(|needle| line.contains(needle)))
            .count()
    };

    for (honeypot, class) in [(&incompatible, "incompatible"), (&retryable, "retryable")] {
        let bearer = token("honeypot");
        let listen: SocketAddr = format!("127.0.0.1:{}", honeypot.port).parse().unwrap();
        let record = record_dial_in(listen, &bearer, &[]);
        let endpoint = start_endpoint("endpoint-honeypot", &record, vec![]);
        tokio::time::timeout(Duration::from_secs(8), async {
            while honeypot.hits.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the endpoint never dialed the honeypot");
        tokio::time::timeout(Duration::from_secs(8), async {
            while lines_with(&["endpoint cannot reach its kernel", class]) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the endpoint direction's refused upgrade was never logged");
        endpoint.shutdown().await;
    }

    for (tag, honeypot, class) in [
        ("k426", &incompatible, "incompatible"),
        ("k503", &retryable, "retryable"),
    ] {
        let bearer = token(tag);
        let record = EndpointRecord {
            link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
                dial: format!("ws://127.0.0.1:{}/rutis", honeypot.port),
                tls: None,
                credentials: Some(Credentials::BearerToken(bearer)),
                reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
                client_certificate: None,
                client_key: None,
            }),
            exports: vec![],
        };
        let config = config_for(vec![(format!("endpoint-honeypot-{tag}"), record)]);
        let baseline = honeypot.hits.load(Ordering::SeqCst);
        let kernel = mount_kernel(config).await;
        tokio::time::timeout(Duration::from_secs(8), async {
            while honeypot.hits.load(Ordering::SeqCst) == baseline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the kernel never dialed the honeypot");
        tokio::time::timeout(Duration::from_secs(8), async {
            while lines_with(&["endpoint dial failed", class]) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the kernel direction's refused upgrade was never logged");
        kernel.shutdown().await;
    }

    let logged = captured_log();
    let delta = &logged[log_start.min(logged.len())..];
    for needle in ["HONEYPOT-INCOMPATIBLE", "HONEYPOT-RETRYABLE"] {
        assert!(
            !delta.contains(needle),
            "the far end's refusal body reached the log: {needle}"
        );
    }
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

#[tokio::test]
async fn wildcard_exports_are_ready_when_the_link_connects() {
    tracing_log();
    let port = pick_port();
    let bearer = token("wildcard");
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &bearer, &["*"]);
    let config = config_for(vec![("endpoint-wildcard", record.clone())]);
    let kernel = mount_kernel(config).await;
    let root_dir = tempdir("fs-wildcard");
    std::fs::write(root_dir.join("seed.txt"), "hello wildcard").unwrap();
    let endpoint = start_endpoint("endpoint-wildcard", &record, vec![root_dir.clone()]);
    wait_connected(&kernel.registry, "endpoint-wildcard").await;

    let read: Result<Value, _> = invoke_exported(
        &kernel.registry,
        "endpoint-wildcard",
        "fsHost",
        "read",
        (json!({ "path": format!("{}/seed.txt", root_dir.display()) }),),
    )
    .await;
    assert!(
        read.is_ok(),
        "fsHost was not ready when the link went Connected: {read:?}"
    );
    let info: Result<Value, _> = invoke_exported(
        &kernel.registry,
        "endpoint-wildcard",
        "hostPlatform",
        "info",
        json!([]),
    )
    .await;
    assert!(
        info.is_ok(),
        "hostPlatform was not ready when the link went Connected: {info:?}"
    );

    endpoint.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test]
#[cfg(unix)]
async fn flapping_links_escalate_backoff_regardless_of_teardown() {
    tracing_log();
    let bearer = token("backoff");
    let mut probe_kernel = start_probe_kernel(&bearer);
    let listen = probe_kernel
        .url()
        .replace("ws://", "")
        .replace("/rutis", "");
    let record = EndpointRecord {
        link: LinkDirection::EndpointConnects(EndpointDialIn {
            listen,
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
        }),
        exports: vec!["hostPlatform".to_owned()],
    };
    let root_dir = tempdir("fs-backoff");
    let endpoint = start_endpoint("endpoint-backoff", &record, vec![root_dir.clone()]);

    async fn flap_once(
        probe_kernel: &mut ProbeKernel,
        work: &Path,
        flap: usize,
        hold: Duration,
    ) -> tokio::time::Instant {
        let channel = probe_kernel.accept(Duration::from_secs(25)).await;
        let mut probe = WireProbe::accepted_as_kernel(KERNEL_ID, channel);
        probe.send_hello();
        probe.send_service_offers();
        let announce = probe
            .announced("hostPlatform", Duration::from_secs(8))
            .await
            .unwrap_or_else(|| panic!("flap {flap}: hostPlatform was never announced"));
        let spawn_reference =
            WireProbe::announced_method_reference(&announce, "hostPlatform", "spawn")
                .unwrap_or_else(|| panic!("flap {flap}: the announce carried no spawn reference"));
        let tree = slow_process_tree(work);
        let cancelled_reference = probe.next_reference.fetch_add(1, Ordering::SeqCst);
        let (call, written) = probe.send_call_with_args(
            spawn_reference,
            vec![
                WireProbe::tagged_data(json!({
                    "taskId": format!("flap-{flap}"),
                    "command": format!("sh {}", tree.script),
                    "cwd": work.to_string_lossy(),
                    "workspace": work.to_string_lossy(),
                    "roots": [work.to_string_lossy()],
                    "outputDir": work.to_string_lossy(),
                    "confine": "none"
                })),
                WireProbe::reference_value(cancelled_reference),
            ],
        );
        written
            .unwrap_or_else(|error| panic!("flap {flap}: the spawn call never went out: {error}"));
        let reply = probe
            .settle_invoke(&call, Duration::from_secs(8))
            .await
            .unwrap_or_else(|| panic!("flap {flap}: the spawn call never settled"));
        assert_eq!(
            reply.get("op").and_then(|op| op.as_str()),
            Some("return"),
            "flap {flap}: the spawn call was thrown, the session never served: {reply:?}"
        );
        wait_tree_present(&tree, "the flap's sleeper").await;
        tokio::time::sleep(hold).await;
        probe.close();
        tokio::time::Instant::now()
    }

    let mut flap_end = tokio::time::Instant::now();
    for flap in 1..=3 {
        flap_end = flap_once(
            &mut probe_kernel,
            &root_dir,
            flap,
            Duration::from_millis(300),
        )
        .await;
    }
    let connected = probe_kernel.accept_in(Duration::from_secs(25)).await;
    let arrived = connected.expect("the endpoint stopped reconnecting after its flaps");
    let earliest_correct = flap_end + Duration::from_millis(4_500);
    assert!(
        arrived >= earliest_correct,
        "the fourth dial arrived {:?} after the third flap ended: the backoff did not escalate across three flaps — the slow teardown counted into the links' lifetimes (escalated timing: teardown ~2 s plus 4 s of backoff)",
        arrived.duration_since(flap_end),
    );

    let healthy_end = flap_once(
        &mut probe_kernel,
        &root_dir,
        4,
        Duration::from_millis(1_400),
    )
    .await;
    let connected = probe_kernel.accept_in(Duration::from_secs(25)).await;
    let arrived = connected.expect("the endpoint stopped reconnecting after a healthy link");
    let since_drop = arrived.duration_since(healthy_end);
    assert!(
        since_drop < Duration::from_secs(5),
        "the dial after a healthy link arrived {since_drop:?} after it ended: the backoff never reset (a healthy link redials at teardown ~2 s plus the one-second base)"
    );

    endpoint.shutdown().await;
}

struct ReleaseHostHolds {
    deliver: Arc<dim_app_server::endpoint::host::ListenerDeliverHold>,
    drain: Arc<dim_app_server::endpoint::host::HostHold>,
    stop: CancellationToken,
}

impl Drop for ReleaseHostHolds {
    fn drop(&mut self) {
        self.stop.cancel();
        self.deliver.release();
        self.drain.release();
    }
}

#[tokio::test]
async fn post_cancel_delivery_before_drain_creates_no_root_or_task() {
    tracing_log();
    let port = pick_port();
    let bearer = token("late-deliver");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: format!("ws://127.0.0.1:{port}/rutis"),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec![],
    };
    let host_config = EndpointHostConfig::from_enrollment_for_testing(
        "endpoint-late-deliver",
        PeerId::new(KERNEL_ID).unwrap(),
        &record,
        vec![],
        None,
    )
    .unwrap();
    let deliver_hold = host_config.hold_next_listener_deliver();
    let drain_hold = host_config.hold_next_listener_drain();
    let counters = host_config.listener_counters();
    let stop = CancellationToken::new();
    let host_stop = stop.clone();
    let host_task = tokio::spawn(async move { run_endpoint_host(host_config, host_stop).await });

    let _cleanup = ReleaseHostHolds {
        deliver: deliver_hold.clone(),
        drain: drain_hold.clone(),
        stop: stop.clone(),
    };

    let url = format!("ws://127.0.0.1:{port}/rutis");
    let credential = rutis_bridge::websocket::Credential::Bearer(bearer);
    let dial_url = url.clone();
    let dial_credential = credential.clone();
    let dial_task = tokio::spawn(async move {
        let mut last_error = None;
        tokio::time::timeout(TIMEOUT, async {
            loop {
                match rutis_bridge::websocket::dial(
                    &dial_url,
                    "rutis.5",
                    Some(&dial_credential),
                    &rutis_bridge::websocket::Trust::default(),
                    &rutis_bridge::websocket::Limits::default(),
                )
                .await
                {
                    Ok(channel) => break WireProbe::accepted_as_kernel(KERNEL_ID, channel),
                    Err(error) => {
                        last_error = Some(error.to_string());
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("endpoint listener never accepted the connection (last_error={last_error:?})")
        })
    });

    tokio::time::timeout(TIMEOUT, deliver_hold.reached())
        .await
        .expect("deliver callback never reached its pre-insert hold");

    stop.cancel();
    tokio::time::timeout(TIMEOUT, drain_hold.reached())
        .await
        .expect("listener stop never reached its pre-drain hold");

    deliver_hold.release();
    tokio::time::timeout(TIMEOUT, deliver_hold.completed())
        .await
        .expect("deliver callback never finished after release");

    let mut probe = tokio::time::timeout(TIMEOUT, dial_task)
        .await
        .expect("dial task never returned after deliver release")
        .expect("dial task panicked");

    let roots = counters.roots_created();
    let tasks = counters.tasks_spawned();
    let greeted = probe
        .read_until(Duration::from_secs(3), false, |frame| {
            frame.get("op").and_then(|op| op.as_str()) == Some("hello")
        })
        .await;
    let closed = greeted.is_none() && probe.wait_wire_closed(Duration::from_secs(3)).await;

    let post_cancel_admitted = match rutis_bridge::websocket::dial(
        &url,
        "rutis.5",
        Some(&credential),
        &rutis_bridge::websocket::Trust::default(),
        &rutis_bridge::websocket::Limits::default(),
    )
    .await
    {
        Ok(channel) => {
            channel.closer.close(rutis_bridge::channel::Close::Done);
            true
        }
        Err(_) => false,
    };

    drain_hold.release();
    let stopped = tokio::time::timeout(Duration::from_secs(15), host_task)
        .await
        .expect("endpoint host never exited after drain release")
        .expect("endpoint host task panicked");
    probe.close();

    assert_eq!(
        (roots, tasks),
        (0, 0),
        "post-cancel delivery before drain created generation state (roots={roots}, tasks={tasks})"
    );
    assert!(
        greeted.is_none(),
        "post-cancel delivery before drain greeted on the wire: {greeted:?}"
    );
    assert!(
        closed,
        "post-cancel delivery before drain did not close the rejected channel"
    );
    assert!(
        !post_cancel_admitted,
        "listener admit accepted a new upgrade after stop cancellation"
    );
    assert!(
        stopped.is_ok(),
        "endpoint host did not stop cleanly: {stopped:?}"
    );
}

struct ReleasePublishHolds {
    publish: Arc<dim_app_server::endpoint::host::HostHold>,
    drain: Arc<dim_app_server::endpoint::host::HostHold>,
    stop: CancellationToken,
}

impl Drop for ReleasePublishHolds {
    fn drop(&mut self) {
        self.stop.cancel();
        self.publish.release();
        self.drain.release();
    }
}

#[tokio::test]
async fn post_admission_cancel_before_publish_skips_publication_and_reclaims_root() {
    tracing_log();
    let port = pick_port();
    let bearer = token("cancel-before-publish");
    let record = EndpointRecord {
        link: LinkDirection::KernelConnects(dim_app_server::endpoint::config::KernelDialOut {
            dial: format!("ws://127.0.0.1:{port}/rutis"),
            tls: None,
            credentials: Some(Credentials::BearerToken(bearer.clone())),
            reconnect: dim_app_server::endpoint::config::ReconnectConfig::default(),
            client_certificate: None,
            client_key: None,
        }),
        exports: vec![],
    };
    let host_config = EndpointHostConfig::from_enrollment_for_testing(
        "endpoint-cancel-publish",
        PeerId::new(KERNEL_ID).unwrap(),
        &record,
        vec![],
        None,
    )
    .unwrap();
    let publish_hold = host_config.hold_listener_publish(2);
    let drain_hold = host_config.hold_next_listener_drain();
    let counters = host_config.listener_counters();
    let stop = CancellationToken::new();
    let host_stop = stop.clone();
    let host_task = tokio::spawn(async move { run_endpoint_host(host_config, host_stop).await });

    let _cleanup = ReleasePublishHolds {
        publish: publish_hold.clone(),
        drain: drain_hold.clone(),
        stop: stop.clone(),
    };

    let url = format!("ws://127.0.0.1:{port}/rutis");
    let credential = rutis_bridge::websocket::Credential::Bearer(bearer);

    let dial_probe = |url: String, credential: rutis_bridge::websocket::Credential| async move {
        let mut last_error = None;
        tokio::time::timeout(TIMEOUT, async {
            loop {
                match rutis_bridge::websocket::dial(
                    &url,
                    "rutis.5",
                    Some(&credential),
                    &rutis_bridge::websocket::Trust::default(),
                    &rutis_bridge::websocket::Limits::default(),
                )
                .await
                {
                    Ok(channel) => break WireProbe::accepted_as_kernel(KERNEL_ID, channel),
                    Err(error) => {
                        last_error = Some(error.to_string());
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("endpoint listener never accepted connection (last_error={last_error:?})")
        })
    };

    let mut probe_1 = dial_probe(url.clone(), credential.clone()).await;
    let hello_1 = probe_1
        .read_until(Duration::from_secs(5), false, |frame| {
            frame.get("op").and_then(|op| op.as_str()) == Some("hello")
        })
        .await
        .expect("generation 1 never greeted");
    assert_eq!(
        hello_1.get("endpoint").and_then(|id| id.as_str()),
        Some("endpoint-cancel-publish")
    );
    probe_1.send_hello();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if counters.published_generations() == vec![1] {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("generation 1 never published");

    let mut probe_2 = dial_probe(url, credential).await;
    let hello_2 = probe_2
        .read_until(Duration::from_secs(5), false, |frame| {
            frame.get("op").and_then(|op| op.as_str()) == Some("hello")
        })
        .await
        .expect("generation 2 never greeted");
    assert_eq!(
        hello_2.get("endpoint").and_then(|id| id.as_str()),
        Some("endpoint-cancel-publish")
    );
    probe_2.send_hello();

    tokio::time::timeout(TIMEOUT, publish_hold.reached())
        .await
        .expect("generation 2 never reached pre-publish hold after admission");
    assert_eq!(counters.published_generations(), vec![1]);
    assert!(counters.replaced_generations().is_empty());

    stop.cancel();
    publish_hold.release();

    tokio::time::timeout(TIMEOUT, publish_hold.completed())
        .await
        .expect("generation 2 never completed publish branch after release");
    tokio::time::timeout(TIMEOUT, drain_hold.reached())
        .await
        .expect("listener stop never reached pre-drain hold");

    let published_before_drain = counters.published_generations();
    let replaced_before_drain = counters.replaced_generations();
    let shutdown_before_drain = counters.shutdown_generations();
    let probe_2_closed_before_drain = probe_2.wait_wire_closed(Duration::from_secs(3)).await;

    drain_hold.release();
    let stopped = tokio::time::timeout(Duration::from_secs(15), host_task)
        .await
        .expect("endpoint host never exited after drain release")
        .expect("endpoint host task panicked");
    let probe_1_closed = probe_1.wait_wire_closed(Duration::from_secs(3)).await;
    probe_1.close();
    probe_2.close();

    assert_eq!(
        published_before_drain,
        vec![1],
        "post-admission cancellation before publish still published generation 2"
    );
    assert!(
        replaced_before_drain.is_empty(),
        "post-admission cancellation before publish replaced generation 1: {replaced_before_drain:?}"
    );
    assert!(
        shutdown_before_drain.contains(&2),
        "rejected generation 2 root was not reclaimed before drain: {shutdown_before_drain:?}"
    );
    assert!(
        probe_2_closed_before_drain,
        "rejected generation 2 wire was not closed before drain"
    );
    assert!(
        stopped.is_ok(),
        "endpoint host did not stop cleanly: {stopped:?}"
    );
    assert!(
        probe_1_closed,
        "generation 1 wire was not closed during host stop"
    );
    assert_eq!(counters.roots_created(), 2);
    let mut all_shutdown = counters.shutdown_generations();
    all_shutdown.sort_unstable();
    assert_eq!(
        all_shutdown,
        vec![1, 2],
        "not all built generation roots were reclaimed by host exit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn remote_workspace_operations_and_execution_flows() {
    tracing_log();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/endpoint_tls");
    let tls = dim_app_server::endpoint::config::TlsConfig {
        certificate: Some(fixtures.join("server.pem")),
        private_key: Some(fixtures.join("server-key.pem")),
        ca: Some(fixtures.join("ca.pem")),
        system_roots: Some(false),
    };
    let client_der = pem_first_certificate(&std::fs::read(fixtures.join("client.pem")).unwrap());
    use sha2::Digest;
    let fingerprint = sha2::Sha256::digest(&client_der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let port = pick_port();
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = EndpointRecord {
        link: LinkDirection::EndpointConnects(EndpointDialIn {
            listen: listen.to_string(),
            tls: Some(tls),
            credentials: Some(Credentials::CertificateFingerprint(fingerprint)),
        }),
        exports: vec!["fsHost".to_owned(), "hostPlatform".to_owned()],
    };
    let config = config_for(vec![("endpoint-work", record.clone())]);
    let kernel = mount_kernel(config).await;

    let root_dir = TempTree::new("fs-workspace");
    let work = root_dir.join("repo");
    std::fs::create_dir_all(&work).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&work)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "--allow-empty",
        "-qm",
        "initial",
    ]);
    let linked = root_dir.join("linked");
    git(&[
        "worktree",
        "add",
        "--detach",
        "-q",
        linked.to_str().unwrap(),
        "HEAD",
    ]);
    let endpoint = start_endpoint_with_certificate(
        "endpoint-work",
        &record,
        vec![(*root_dir).clone()],
        Some((
            &fixtures.join("client.pem"),
            &fixtures.join("client-key.pem"),
        )),
    );
    wait_connected(&kernel.registry, "endpoint-work").await;

    let boundary = json!({
        "workspace": work.to_string_lossy(),
        "home": work.to_string_lossy(),
        "readOnlyRoots": []
    });
    let outside = root_dir.join("outside.txt");
    std::fs::write(&outside, "outside bytes\n").unwrap();

    let resolved: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "resolve",
        (json!({
            "path": linked.join("marker").to_string_lossy(),
            "cwd": work.to_string_lossy(),
            "workspace": work.to_string_lossy(),
            "recognize": true
        }),),
    )
    .await
    .unwrap();
    assert_eq!(
        resolved["worktree"]["repository"].as_str(),
        Some(
            std::fs::canonicalize(work.join(".git"))
                .unwrap()
                .to_string_lossy()
                .as_ref()
        ),
        "a linked checkout of the same repository must be recognized: {resolved}"
    );
    assert!(resolved["discoveryError"].is_null(), "{resolved}");

    let write: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "workspaceWrite",
        (json!({
            "cwd": work.to_string_lossy(),
            "input": { "path": "notes.txt", "content": "first line\n" },
            "binding": { "state": "none" },
            "boundary": boundary
        }),),
    )
    .await
    .unwrap();
    assert_eq!(
        write["result"]["isError"],
        json!(null),
        "workspace write failed: {write}"
    );
    let binding = write["binding"].clone();
    assert!(
        binding["rawRevision"].as_array().is_some(),
        "the write must return a fresh text binding: {write}"
    );

    let read: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "workspaceRead",
        (json!({
            "cwd": work.to_string_lossy(),
            "input": { "path": "notes.txt" },
            "boundary": boundary
        }),),
    )
    .await
    .unwrap();
    assert!(
        read["result"]["content"]
            .as_str()
            .is_some_and(|text| text.contains("first line")),
        "workspace read lost its content: {read}"
    );

    let edit: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "edit",
        (json!({
            "cwd": work.to_string_lossy(),
            "input": {
                "path": "notes.txt",
                "edits": [{ "oldText": "first", "newText": "second" }]
            },
            "binding": binding,
            "boundary": boundary
        }),),
    )
    .await
    .unwrap();
    assert_eq!(
        edit["result"]["isError"],
        json!(null),
        "workspace edit failed: {edit}"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("notes.txt")).unwrap(),
        "second line\n"
    );

    let rejected: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "workspaceWrite",
        (json!({
            "cwd": work.to_string_lossy(),
            "input": { "path": outside.to_string_lossy(), "content": "escape\n" },
            "binding": { "state": "none" },
            "boundary": boundary
        }),),
    )
    .await
    .unwrap();
    assert_eq!(
        rejected["result"]["structuredContent"]["code"],
        json!("outside_file_roots"),
        "writes outside the workspace boundary must be rejected: {rejected}"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "outside bytes\n"
    );

    let crowded = work.join("crowded");
    std::fs::create_dir_all(&crowded).unwrap();
    for index in 0..2_000 {
        std::fs::write(
            crowded.join(format!("entry-{index:04}.txt")),
            format!("payload {index}\n"),
        )
        .unwrap();
    }
    std::fs::write(crowded.join("needle.txt"), "needle-here\n").unwrap();
    let glob: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "glob",
        (json!({
            "cwd": work.to_string_lossy(),
            "input": { "pattern": "needle.txt", "path": "crowded" },
            "boundary": boundary
        }),),
    )
    .await
    .unwrap();
    assert!(
        glob["content"]
            .as_str()
            .is_some_and(|text| text.contains("needle.txt")),
        "glob missed the needle: {glob}"
    );
    assert_eq!(glob["isError"], json!(null), "glob errored: {glob}");
    let grep: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "grep",
        (json!({
            "cwd": work.to_string_lossy(),
            "input": { "pattern": "needle-here", "outputMode": "files", "path": "crowded" },
            "boundary": boundary
        }),),
    )
    .await
    .unwrap();
    assert!(
        grep["content"]
            .as_str()
            .is_some_and(|text| text.contains("needle")),
        "grep missed the needle over a single call: {grep}"
    );
    assert_eq!(grep["isError"], json!(null), "grep errored: {grep}");
    let mentions: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "fsHost",
        "mentions",
        (json!({
            "cwd": work.to_string_lossy(),
            "query": "notes",
            "limit": 10
        }),),
    )
    .await
    .unwrap();
    assert!(
        mentions["candidates"]
            .as_array()
            .is_some_and(|candidates| candidates
                .iter()
                .any(|candidate| { candidate["relativePath"].as_str() == Some("notes.txt") })),
        "mentions missed notes.txt: {mentions}"
    );

    let foreground = spawn_and_wait(
        &kernel.registry,
        "endpoint-work",
        &work,
        "foreground",
        "printf foreground-done > fg.txt",
    )
    .await;
    assert_eq!(foreground["exitCode"], json!(0), "{foreground}");
    assert_eq!(
        std::fs::read_to_string(work.join("fg.txt")).unwrap(),
        "foreground-done"
    );

    let failing = spawn_and_wait(
        &kernel.registry,
        "endpoint-work",
        &work,
        "failing",
        "exit 7",
    )
    .await;
    assert_eq!(failing["exitCode"], json!(7), "{failing}");

    let args = spawn_args(
        &work,
        "backgrounded",
        "sleep 0.2; printf bg-done | tee bg.txt",
        Default::default(),
    );
    let _: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "spawn",
        args,
    )
    .await
    .unwrap();
    let mut settled = false;
    let mut output: Value = json!(null);
    for _ in 0..100 {
        output = invoke_exported(
            &kernel.registry,
            "endpoint-work",
            "hostPlatform",
            "output",
            (json!({ "taskId": "backgrounded" }),),
        )
        .await
        .unwrap();
        if work.join("bg.txt").exists() {
            settled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(settled, "the backgrounded command never produced bg.txt");
    assert!(
        output["text"]
            .as_str()
            .is_some_and(|text| text.contains("bg-done")),
        "the backgrounded output must keep the command text: {output}"
    );
    assert_eq!(output["truncated"], json!(false), "{output}");

    let args = spawn_args(&work, "hanging", "sleep 60", Default::default());
    let _: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "spawn",
        args,
    )
    .await
    .unwrap();
    let waiting = {
        let registry = kernel.registry.clone();
        tokio::spawn(async move {
            let reply: Result<Value, _> = registry
                .invoke(
                    "endpoint-work",
                    "hostPlatform",
                    "wait",
                    (
                        json!({ "taskId": "hanging", "timeoutMs": 120_000 }),
                        never_cancelled(),
                    ),
                )
                .await;
            reply
        })
    };
    let mut alive = false;
    for _ in 0..40 {
        let probe: Value = invoke_exported(
            &kernel.registry,
            "endpoint-work",
            "hostPlatform",
            "output",
            (json!({ "taskId": "hanging" }),),
        )
        .await
        .unwrap();
        if probe.is_object() {
            alive = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(alive, "the hanging task never became observable");
    let _: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "kill",
        (json!({ "taskId": "hanging" }),),
    )
    .await
    .unwrap();
    let waited = tokio::time::timeout(TIMEOUT, waiting)
        .await
        .expect("the wait never settled")
        .expect("the wait task panicked");
    let waited = waited.expect("the wait call itself must survive a kill: {waited:?}");
    assert!(
        matches!(
            waited["status"].as_str(),
            Some("signaled" | "cancelled" | "exited")
        ) && waited["exitCode"].as_i64() != Some(0),
        "a killed command must settle in a non-clean terminal state: {waited:?}"
    );

    let shell: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "shell",
        (json!({
            "taskId": "pty-shell",
            "cwd": work.to_string_lossy(),
            "workspace": work.to_string_lossy(),
            "roots": [work.to_string_lossy()],
            "outputDir": work.to_string_lossy(),
            "cols": 80,
            "rows": 24
        }),),
    )
    .await
    .unwrap();
    assert_eq!(shell["taskId"], json!("pty-shell"), "{shell}");
    let _: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "write",
        (json!({
            "taskId": "pty-shell",
            "data": base64_encode(b"printf pty-done > pty.txt\nexit\n")
        }),),
    )
    .await
    .unwrap();
    let mut pty_done = false;
    for _ in 0..100 {
        if work.join("pty.txt").exists() {
            pty_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pty_done, "the PTY shell never ran its command");
    let waited: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "wait",
        (
            json!({ "taskId": "pty-shell", "timeoutMs": 10_000 }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        waited["status"].as_str(),
        Some("exited"),
        "pty wait: {waited}"
    );
    assert_eq!(waited["exitCode"], json!(0), "pty exit: {waited}");

    let escape_shell: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "shell",
        (json!({
            "taskId": "pty-escape",
            "cwd": work.to_string_lossy(),
            "workspace": work.to_string_lossy(),
            "roots": [work.to_string_lossy()],
            "outputDir": work.to_string_lossy(),
            "cols": 80,
            "rows": 24
        }),),
    )
    .await
    .unwrap();
    assert_eq!(
        escape_shell["taskId"],
        json!("pty-escape"),
        "{escape_shell}"
    );
    let _: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "write",
        (json!({
            "taskId": "pty-escape",
            "data": base64_encode(b"printf escape > ../pty-outside-escape.txt\nexit\n")
        }),),
    )
    .await
    .unwrap();
    let pty_escaped: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "wait",
        (
            json!({ "taskId": "pty-escape", "timeoutMs": 10_000 }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(pty_escaped["status"].as_str(), Some("exited" | "signaled")),
        "the escape pty must settle: {pty_escaped}"
    );
    assert!(
        !root_dir.join("pty-outside-escape.txt").exists(),
        "a confined pty escaped the workspace: {pty_escaped}"
    );

    let confined_args = spawn_args(
        &work,
        "sandboxed-confined",
        "printf escape > ../outside-escape.txt",
        {
            let mut extra = serde_json::Map::new();
            extra.insert("confine".into(), json!("settings"));
            extra
        },
    );
    let _: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "spawn",
        confined_args,
    )
    .await
    .unwrap();
    let escaped: Value = invoke_exported(
        &kernel.registry,
        "endpoint-work",
        "hostPlatform",
        "wait",
        (
            json!({ "taskId": "sandboxed-confined", "timeoutMs": 10_000 }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert!(
        !root_dir.join("outside-escape.txt").exists(),
        "a sandboxed command escaped the workspace: {escaped}"
    );
    assert!(
        matches!(
            escaped["status"].as_str(),
            Some("exited" | "signaled" | "cancelled" | "timedOut")
        ),
        "the out-of-bounds command must reach a terminal state, not keep running: {escaped}"
    );
    assert_ne!(
        escaped["exitCode"],
        json!(0),
        "a sandboxed out-of-bounds write must not exit cleanly: {escaped}"
    );

    endpoint.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_endpoint_process_settings_follow_the_user_document() {
    let _serial = endpoint_settings_lock().lock().await;
    tracing_log();
    let home = endpoint_settings_home(r#"{"sandbox": false, "network": false, "env": []}"#);
    let root_dir = tempdir("settings-off");
    let work = root_dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let port = pick_port();
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(listen, &token("settings-off"), &["fsHost", "hostPlatform"]);
    let kernel = mount_kernel(config_for(vec![("settings-off", record.clone())])).await;
    let endpoint =
        start_endpoint_with_home("settings-off", &record, vec![root_dir.clone()], Some(home));
    wait_connected(&kernel.registry, "settings-off").await;
    let args = spawn_args(
        &work,
        "settings-off-write",
        "printf free > ../settings-off-escape.txt",
        {
            let mut extra = serde_json::Map::new();
            extra.insert("confine".into(), json!("settings"));
            extra
        },
    );
    let _: Value = invoke_exported(
        &kernel.registry,
        "settings-off",
        "hostPlatform",
        "spawn",
        args,
    )
    .await
    .unwrap();
    let escaped: Value = invoke_exported(
        &kernel.registry,
        "settings-off",
        "hostPlatform",
        "wait",
        (
            json!({ "taskId": "settings-off-write", "timeoutMs": 10_000 }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        escaped["exitCode"],
        json!(0),
        "sandbox off in the user document must run the command unconfined: {escaped}"
    );
    assert!(
        root_dir.join("settings-off-escape.txt").exists(),
        "an unsandboxed write outside the workspace lands: {escaped}"
    );
    endpoint.shutdown().await;
    kernel.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_endpoint_network_follows_the_user_document() {
    let _serial = endpoint_settings_lock().lock().await;
    let home = endpoint_settings_home(r#"{"sandbox": true, "network": false, "env": []}"#);
    let root_dir = tempdir("settings-nonetwork");
    let work = root_dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let port = pick_port();
    let listen: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let record = record_dial_in(
        listen,
        &token("settings-nonetwork"),
        &["fsHost", "hostPlatform"],
    );
    let kernel = mount_kernel(config_for(vec![("settings-nonetwork", record.clone())])).await;
    let endpoint = start_endpoint_with_home(
        "settings-nonetwork",
        &record,
        vec![root_dir.clone()],
        Some(home),
    );
    wait_connected(&kernel.registry, "settings-nonetwork").await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let net_port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            use std::io::Write;
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let args = spawn_args(
        &work,
        "no-network",
        &format!("curl -s -o /dev/null -m 4 'http://127.0.0.1:{net_port}/' && printf done"),
        {
            let mut extra = serde_json::Map::new();
            extra.insert("confine".into(), json!("settings"));
            extra
        },
    );
    let _: Value = invoke_exported(
        &kernel.registry,
        "settings-nonetwork",
        "hostPlatform",
        "spawn",
        args,
    )
    .await
    .unwrap();
    let waited: Value = invoke_exported(
        &kernel.registry,
        "settings-nonetwork",
        "hostPlatform",
        "wait",
        (
            json!({ "taskId": "no-network", "timeoutMs": 12_000 }),
            never_cancelled(),
        ),
    )
    .await
    .unwrap();
    let output = format!("{waited}");
    assert!(
        !output.contains("done"),
        "network must be denied when the user document turns it off: {waited}"
    );
    endpoint.shutdown().await;
    kernel.shutdown().await;
}
