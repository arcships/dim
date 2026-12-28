use crate::Error;
use rutis::host::CtxHost;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinSet,
};

const FRAME_LIMIT: u64 = 2 * 1024 * 1024;
const MAX_CALLS: usize = 64;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Method {
    Open,
    Receive,
    Next,
    Close,
}

impl Method {
    fn name(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Receive => "receive",
            Self::Next => "next",
            Self::Close => "close",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum FromHost {
    Call {
        id: u64,
        method: Method,
        request: Value,
    },
    Admitted {
        id: u64,
        result: Option<MobileAdmissionReply>,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ToHost {
    Ready,
    Check {
        id: u64,
        request: MobileAdmissionRequest,
    },
    Reply {
        id: u64,
        ok: bool,
        result: Option<Value>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MobileAdmissionRequest {
    admission_id: String,
    write: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MobileAdmissionReply {
    eligibility: Option<MobileEligibility>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MobileEligibility {
    owner: String,
    provider_id: String,
    client_policy: MobileClientPolicy,
    allowed_models: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MobileClientPolicy {
    name: String,
    issuer: String,
    subject: String,
}

type Checks = Arc<Mutex<HashMap<u64, oneshot::Sender<Option<MobileAdmissionReply>>>>>;

struct MobileAdmission {
    next: AtomicU64,
    checking: Checks,
    output: mpsc::Sender<ToHost>,
}

struct CheckGuard {
    id: u64,
    checking: Checks,
}

impl Drop for CheckGuard {
    fn drop(&mut self) {
        self.checking.lock().unwrap().remove(&self.id);
    }
}

#[rutis::service]
impl MobileAdmission {
    pub async fn check(&self, request: MobileAdmissionRequest) -> io::Result<MobileAdmissionReply> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (send, receive) = oneshot::channel();
        let guard = CheckGuard {
            id,
            checking: self.checking.clone(),
        };
        {
            let mut checks = guard.checking.lock().unwrap();
            if checks.len() >= MAX_CALLS {
                return Err(io::Error::other("mobile admission is busy"));
            }
            checks.insert(id, send);
        }
        self.output
            .send(ToHost::Check { id, request })
            .await
            .map_err(|_| io::Error::other("mobile sharing host closed"))?;
        receive.await.ok().flatten().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "mobile admission denied")
        })
    }
}

pub(crate) async fn serve(path: &Path) -> Result<(), Error> {
    use rutis_host::{
        config::{HostConfig, Restart},
        host::Host,
    };
    let mut config = HostConfig::read(path)?;
    if let Some(go) = &mut config.runtimes.go {
        go.restart = Restart::Exit;
    }
    let host = Host::start(&config).await?;
    let mut exits = host.supervise();
    let root = host.root();
    let (output, mut outgoing) = mpsc::channel(MAX_CALLS);
    let checking = Checks::default();
    root.provide(MobileAdmission {
        next: AtomicU64::new(1),
        checking: checking.clone(),
        output: output.clone(),
    })?;
    let result = async {
        host.start_rows(config.rows()).await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::wait_for_rows(&host),
        )
        .await??;
        if host.service("mobileRemote").is_none() {
            return Err("mobileRemote service is unavailable".into());
        }
        output.send(ToHost::Ready).await?;
        let mut stdout = tokio::io::stdout();
        let write = async {
            while let Some(message) = outgoing.recv().await {
                let mut frame = serde_json::to_vec(&message)?;
                frame.push(b'\n');
                stdout.write_all(&frame).await?;
                stdout.flush().await?;
            }
            Ok::<_, Error>(())
        };
        let read = async {
            let mut stdin = BufReader::new(tokio::io::stdin());
            let mut calls = JoinSet::new();
            let mut frame = Vec::new();
            loop {
                let mut limited = (&mut stdin).take(FRAME_LIMIT - frame.len() as u64);
                tokio::select! {
                    read = limited.read_until(b'\n', &mut frame) => {
                        if read? == 0 && frame.is_empty() {
                            return Ok::<_, Error>(());
                        }
                        if frame.last() != Some(&b'\n') {
                            return Err(io::Error::other("invalid mobile host frame").into());
                        }
                        let message = serde_json::from_slice(&frame)?;
                        frame.clear();
                        match message {
                            FromHost::Admitted { id, result } => {
                                if let Some(waiter) = checking.lock().unwrap().remove(&id) {
                                    let _ = waiter.send(result);
                                }
                            }
                            FromHost::Call { id, method, request } => {
                                if calls.len() >= MAX_CALLS {
                                    return Err("too many mobile host calls".into());
                                }
                                let root = root.clone();
                                let output = output.clone();
                                calls.spawn(async move {
                                    let result = rutis_bridge::session::call_service(
                                        &root, "mobileRemote", method.name(), (request,),
                                    ).await.ok();
                                    let ok = result.is_some();
                                    let _ = output.send(ToHost::Reply { id, ok, result }).await;
                                });
                            }
                        }
                    }
                    _ = calls.join_next(), if !calls.is_empty() => {}
                }
            }
        };
        tokio::select! {
            result = read => result,
            result = write => result,
            (runtime, reason) = exits.next() => Err(format!("{runtime} exited: {reason}").into()),
        }
    }
    .await;
    checking.lock().unwrap().clear();
    root.shutdown().await?;
    result
}
