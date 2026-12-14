use std::path::PathBuf;

use rutis_bridge::channel::PeerId;

use super::config::EndpointRecord;
use super::host::{EndpointHostConfig, run_endpoint_host};

const USAGE: &str = "\
Usage: dimcode endpoint --id <endpoint-id> --kernel-id <kernel-id> --config <path> [--root <path>]...

Run this machine as an execution endpoint of its kernel.

  --id <id>          this endpoint's id, as the kernel enrolled it
  --kernel-id <id>   the kernel's id; a link greeting anything else is dropped
  --config <path>    the endpoint record document (JSON), matching the kernel's enrollment
  --root <path>      a directory fsHost may serve; repeatable, required when fsHost is exported
  --listen <addr>    host:port this endpoint's listener binds; overrides the enrollment address
  --client-certificate <path>  PEM client certificate for certificate-fingerprint admission
  --client-key <path>          PEM private key of the client certificate
";

pub fn main(args: Vec<String>) -> i32 {
    match parse(args) {
        Ok(parsed) => {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("endpoint: cannot start the runtime: {error}");
                    return 1;
                }
            };
            runtime.block_on(run(parsed))
        }
        Err(error) => {
            eprintln!("endpoint: {error}");
            eprint!("{USAGE}");
            2
        }
    }
}

fn endpoint_home() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("DIMCODE_HOME") {
        return std::path::PathBuf::from(home);
    }
    let directory = match env!("CARGO_PKG_VERSION")
        .split_once('-')
        .map(|(_, tail)| tail)
    {
        Some(tail) if tail.starts_with("alpha") => ".dimcode-alpha",
        Some(tail) if tail.starts_with("nightly") => ".dimcode-nightly",
        Some(tail) if tail.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) => ".dimcode",
        Some(_) | None => ".dimcode",
    };
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|home| std::path::PathBuf::from(home).join(directory))
        .unwrap_or_default()
}

struct Parsed {
    config: EndpointHostConfig,
}

fn parse(args: Vec<String>) -> Result<Parsed, String> {
    let mut id = None;
    let mut kernel_id = None;
    let mut config_path = None;
    let mut client_certificate = None;
    let mut client_key = None;
    let mut listen_override = None;
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--id" => id = args.next(),
            "--kernel-id" => kernel_id = args.next(),
            "--config" => config_path = args.next(),
            "--client-certificate" => client_certificate = args.next().map(PathBuf::from),
            "--client-key" => client_key = args.next().map(PathBuf::from),
            "--listen" => listen_override = args.next(),
            "--root" => {
                let Some(root) = args.next() else {
                    return Err("--root needs a path".to_owned());
                };
                roots.push(PathBuf::from(root));
            }
            "--help" | "-h" => return Err(String::new()),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let endpoint = id.ok_or_else(|| "--id is required".to_owned())?;
    let kernel = kernel_id.ok_or_else(|| "--kernel-id is required".to_owned())?;
    let kernel_id = PeerId::new(kernel.clone()).map_err(|error| format!("--kernel-id: {error}"))?;
    let path = config_path.ok_or_else(|| "--config is required".to_owned())?;
    let text =
        std::fs::read_to_string(&path).map_err(|error| format!("cannot read {path}: {error}"))?;
    let record: EndpointRecord = serde_json::from_str(&text)
        .map_err(|error| format!("{path}: invalid endpoint record: {error}"))?;
    if record
        .exports
        .iter()
        .any(|name| name == "fsHost" || name == "*")
        && roots.is_empty()
    {
        return Err("fsHost is exported but no --root is given".to_owned());
    }
    let certificate = match (client_certificate, client_key) {
        (Some(certificate), Some(key)) => Some((certificate, key)),
        (None, None) => None,
        _ => return Err("--client-certificate and --client-key come together".to_owned()),
    };
    let certificate = certificate
        .as_ref()
        .map(|(certificate, key)| (certificate, key));
    let mut config =
        EndpointHostConfig::from_enrollment(&endpoint, kernel_id, &record, roots, certificate)
            .map_err(|error| error.to_string())?;
    config.home = Some(endpoint_home());
    if let Some(listen) = listen_override {
        let bind: std::net::SocketAddr = listen
            .parse()
            .map_err(|error| format!("--listen {listen:?}: {error}"))?;
        config
            .override_listen_bind(bind)
            .map_err(|error| format!("--listen: {error}"))?;
    }
    let _ = kernel;
    Ok(Parsed { config })
}

async fn run(parsed: Parsed) -> i32 {
    let stop = tokio_util::sync::CancellationToken::new();
    let stopping = stop.clone();
    tokio::spawn(async move {
        listen_shutdown().await;
        stopping.cancel();
    });
    match run_endpoint_host(parsed.config, stop).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("endpoint: {error}");
            1
        }
    }
}

async fn listen_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(terminate) => terminate,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    fn args_for(record: &serde_json::Value) -> (Vec<String>, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("dm-endpoint-cli-{}.json", uuid::Uuid::new_v4()));
        let mut file = std::fs::File::create(&path).unwrap();
        write!(file, "{record}").unwrap();
        (
            vec![
                "--id".to_owned(),
                "endpoint-cli".to_owned(),
                "--kernel-id".to_owned(),
                "kernel".to_owned(),
                "--config".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
            path,
        )
    }

    #[test]
    fn parse_rejects_unknown_exports() {
        let (args, path) = args_for(&serde_json::json!({
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9999",
                "credentials": { "bearerToken": "a-long-enough-token" },
                "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" }
            } },
            "exports": ["everything"]
        }));
        let parsed = super::parse(args);
        let _ = std::fs::remove_file(path);
        assert!(parsed.is_err(), "an unknown export parsed");
    }

    #[test]
    fn parse_requires_the_arguments() {
        assert!(super::parse(vec![]).is_err(), "no arguments parsed");
    }

    fn tls_files(dir: &std::path::Path) -> serde_json::Value {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/endpoint_tls");
        for name in ["server.pem", "server-key.pem", "ca.pem"] {
            std::fs::copy(fixtures.join(name), dir.join(name)).unwrap();
        }
        serde_json::json!({
            "certificate": dir.join("server.pem").to_string_lossy(),
            "privateKey": dir.join("server-key.pem").to_string_lossy(),
            "ca": dir.join("ca.pem").to_string_lossy()
        })
    }

    fn tls_dir() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dm-endpoint-cli-tls-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_accepts_query_without_explicit_path_with_listen_override() {
        let dir = tls_dir();
        let tls = tls_files(&dir);
        let record = serde_json::json!({
            "link": { "kernelConnects": {
                "dial": "wss://127.0.0.1:5010?mode=local",
                "credentials": { "bearerToken": "a-long-enough-token" },
                "tls": tls
            } },
            "exports": ["hostPlatform"]
        });
        let (mut args, path) = args_for(&record);
        args.push("--listen".to_owned());
        args.push("127.0.0.1:5011".to_owned());
        let parsed = super::parse(args);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir_all(&dir);
        let parsed = parsed.expect("query-only dial URL with --listen must parse");
        assert_eq!(parsed.config.listen_path(), Some("/"));
    }

    #[test]
    fn parse_refuses_a_plaintext_ws_dial() {
        let (args, path) = args_for(&serde_json::json!({
            "link": { "kernelConnects": {
                "dial": "ws://127.0.0.1:5010/rutis",
                "credentials": { "bearerToken": "a-long-enough-token" }
            } },
            "exports": ["hostPlatform"]
        }));
        let parsed = super::parse(args);
        let _ = std::fs::remove_file(path);
        let error = match parsed {
            Ok(_) => panic!("a plaintext ws dial parsed"),
            Err(error) => error,
        };
        assert!(
            error.contains("wss"),
            "the plaintext refusal must name wss: {error}"
        );
    }

    #[test]
    fn parse_refuses_enrollment_without_credentials() {
        let (args, path) = args_for(&serde_json::json!({
            "link": { "endpointConnects": {
                "listen": "127.0.0.1:9999",
                "tls": { "certificate": "server.pem", "privateKey": "server-key.pem" }
            } },
            "exports": ["hostPlatform"]
        }));
        let parsed = super::parse(args);
        let _ = std::fs::remove_file(path);
        let error = match parsed {
            Ok(_) => panic!("an enrollment without credentials parsed"),
            Err(error) => error,
        };
        assert!(
            error.contains("credentials"),
            "the missing-credentials refusal must name credentials: {error}"
        );
    }
}
