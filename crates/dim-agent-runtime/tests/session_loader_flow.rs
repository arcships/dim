use dim_agent_runtime::{
    Modules, SessionInstanceDefinition, SessionInstanceError, SessionLoader, wait_active,
};
use rutis::host::{CtxHost, Key};
use rutis::{Ctx, Plugin};
use rutis_loader::{Layer, Loader, LoaderPlugin, Patch};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const GROUP: &str = "HeldInstances";
const SETTLED: Duration = Duration::from_secs(10);
const LONG: Duration = Duration::from_secs(3600);

struct Gate;
struct Unprovided;

struct Provider {
    provided: Arc<Notify>,
    release: Arc<Notify>,
}
impl Plugin for Provider {
    type Deps = ();
    fn name(&self) -> &str {
        "test.gate"
    }
    async fn apply(&self, ctx: &Ctx, (): Self::Deps) -> rutis::Result {
        ctx.provide_at(Key::<Gate>::of(), Arc::new(Gate))?;
        self.provided.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

struct Held {
    activated: Arc<Notify>,
}
impl Plugin for Held {
    type Deps = Arc<Gate>;
    fn name(&self) -> &str {
        "HeldRow"
    }
    async fn apply(&self, _: &Ctx, _: Self::Deps) -> rutis::Result {
        self.activated.notify_one();
        Ok(())
    }
}

struct Failed;
impl Plugin for Failed {
    type Deps = ();
    fn name(&self) -> &str {
        "FailedRow"
    }
    async fn apply(&self, _: &Ctx, (): Self::Deps) -> rutis::Result {
        Err(rutis::Error::msg("the row failed on purpose"))
    }
}

struct Missing;
impl Plugin for Missing {
    type Deps = Arc<Unprovided>;
    fn name(&self) -> &str {
        "MissingRow"
    }
    async fn apply(&self, _: &Ctx, _: Self::Deps) -> rutis::Result {
        unreachable!("a row whose provider is missing never starts")
    }
}

async fn install(root: &Ctx, builtins: Modules, row: &str, name: &str) -> Loader {
    let plugin = LoaderPlugin::new(builtins, Default::default());
    let loader = plugin.handle();
    let view = root.plugin(plugin);
    wait_active(root, &[view], SETTLED, &CancellationToken::new())
        .await
        .unwrap();
    let layer = Layer::new(
        "test",
        vec![Patch {
            insert: Some(vec![json!({
                "id": GROUP,
                "group": true,
                "instanced": true,
                "config": [{"id": row, "name": name}],
            })]),
            ..Default::default()
        }],
    );
    loader.reconcile(vec![layer], None).await.unwrap();
    loader
}

fn session_loader(
    loader: Loader,
    root: &Ctx,
    startup_timeout: Duration,
    closing: CancellationToken,
) -> Arc<SessionLoader> {
    Arc::new(SessionLoader::new(
        loader,
        root.clone(),
        None,
        [GROUP.to_owned()].into(),
        startup_timeout,
        closing,
    ))
}

fn definition(id: &str) -> SessionInstanceDefinition {
    SessionInstanceDefinition {
        group: GROUP.to_owned(),
        definition_id: id.to_owned(),
        instance_data: Value::Null,
    }
}

#[tokio::test]
async fn create_waits_for_a_row_whose_provider_is_starting() {
    let root = Ctx::root().unwrap();
    let provided = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let activated = Arc::new(Notify::new());
    let _provider = root.plugin(Provider {
        provided: provided.clone(),
        release: release.clone(),
    });
    tokio::time::timeout(SETTLED, provided.notified())
        .await
        .expect("the provider provides before create starts");

    let mut builtins = Modules::new();
    let start = activated.clone();
    builtins
        .builtins
        .register_with::<Value, _, _>("HeldRow", move |_, _| {
            Ok(Held {
                activated: start.clone(),
            })
        });
    let loader = install(&root, builtins, "HeldRow", "HeldRow").await;
    let session_loader = session_loader(loader, &root, SETTLED, CancellationToken::new());
    let creating = tokio::spawn({
        let session_loader = session_loader.clone();
        async move { session_loader.create(definition("held")).await }
    });

    tokio::time::timeout(SETTLED, async {
        loop {
            if creating.is_finished()
                || root
                    .diagnostics()
                    .plugins
                    .iter()
                    .any(|plugin| plugin.name == "HeldRow")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("create reaches the held row");

    let mut creating = creating;
    for _ in 0..32 {
        tokio::select! {
            biased;
            result = &mut creating => match result {
                Ok(Ok(instance)) => panic!(
                    "create returned the instance {} while the row could not start",
                    instance.instance_id
                ),
                Ok(Err(error)) => {
                    panic!("create returned while the row could not start: {error:?}")
                }
                Err(error) => panic!("create task failed: {error:?}"),
            },
            _ = tokio::task::yield_now() => {}
        }
    }

    release.notify_one();
    let instance = tokio::time::timeout(SETTLED, creating)
        .await
        .expect("create returns once the row starts")
        .expect("create did not panic");
    let instance = match instance {
        Ok(instance) => instance,
        Err(error) => panic!("the held instance is kept: {error:?}"),
    };
    tokio::time::timeout(SETTLED, activated.notified())
        .await
        .expect("the row became active");
    session_loader
        .remove(instance)
        .await
        .expect("the kept instance is removed cleanly");
}

#[tokio::test]
async fn a_failed_row_is_refused_at_once() {
    let root = Ctx::root().unwrap();
    let mut builtins = Modules::new();
    builtins
        .builtins
        .register_with::<Value, _, _>("FailedRow", |_, _| Ok(Failed));
    let loader = install(&root, builtins, "FailedRow", "FailedRow").await;
    let session_loader = session_loader(loader, &root, SETTLED, CancellationToken::new());
    let error = match tokio::time::timeout(SETTLED, session_loader.create(definition("failed")))
        .await
        .expect("a failed row is refused without waiting")
    {
        Ok(instance) => panic!("a failed row is not ready: {}", instance.instance_id),
        Err(error) => error,
    };
    assert!(
        matches!(&error, SessionInstanceError::NotReady(reason) if reason.contains("Failed"))
            || matches!(&error, SessionInstanceError::Cleanup(reason) if reason.contains("failed on purpose")),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_row_whose_provider_is_missing_is_refused_at_once() {
    let root = Ctx::root().unwrap();
    let mut builtins = Modules::new();
    builtins
        .builtins
        .register_with::<Value, _, _>("MissingRow", |_, _| Ok(Missing));
    let loader = install(&root, builtins, "MissingRow", "MissingRow").await;
    let session_loader = session_loader(loader, &root, LONG, CancellationToken::new());
    let error = match tokio::time::timeout(SETTLED, session_loader.create(definition("missing")))
        .await
        .expect("a row waiting for a missing provider is refused without waiting")
    {
        Ok(instance) => panic!(
            "a row with a missing provider is not ready: {}",
            instance.instance_id
        ),
        Err(error) => error,
    };
    assert!(
        matches!(&error, SessionInstanceError::NotReady(reason) if reason.contains("service missing")),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_closing_session_ends_the_wait_at_once() {
    let root = Ctx::root().unwrap();
    let provided = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let _provider = root.plugin(Provider {
        provided: provided.clone(),
        release: release.clone(),
    });
    tokio::time::timeout(SETTLED, provided.notified())
        .await
        .expect("the provider provides before create starts");
    let mut builtins = Modules::new();
    builtins
        .builtins
        .register_with::<Value, _, _>("HeldRow", |_, _| {
            Ok(Held {
                activated: Arc::new(Notify::new()),
            })
        });
    let loader = install(&root, builtins, "HeldRow", "HeldRow").await;
    let closing = CancellationToken::new();
    let session_loader = session_loader(loader, &root, SETTLED, closing.clone());
    closing.cancel();
    let error = match tokio::time::timeout(SETTLED, session_loader.create(definition("closing")))
        .await
        .expect("a closing session ends the wait without waiting")
    {
        Ok(instance) => panic!(
            "a closing session does not keep a new instance: {}",
            instance.instance_id
        ),
        Err(error) => error,
    };
    assert!(
        matches!(&error, SessionInstanceError::NotReady(reason) if reason.contains("session closing")),
        "{error:?}"
    );
}
