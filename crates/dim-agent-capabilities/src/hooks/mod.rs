pub mod document;
mod runner;
mod sources;

pub(crate) use runner::HooksRuntime;
pub use runner::{HooksBranchPlugin, HooksSessionPlugin};

pub use document::{
    CallbackHookEvent, HookCallbackCancelled, HookCallbackDecision, HookCallbackEvent,
    HookCallbackFn, HookCallbackRegistration, HookCallbackReply, HookCallbackToolResponse,
    HookEntry, HookEvent, HookExecution, HookGroup, HookHandler, HookKind, HookState,
    HooksDocument, OnFailure, RegisterHookCallback, callback_entries, entries, handlers,
    validate_matcher,
};
pub use sources::{
    HookSourceId, HookSourceSnapshot, HookSourceState, HookSources, HookSourcesError,
    HookSourcesSnapshot, HookTruncationEvent, HookTruncationSummary, NoHookSources,
    ReadHookSources, ReadHookSourcesRequest,
};
pub(crate) use sources::{
    hook_source_callbacks, hook_sources_home, read_hook_sources, record_hook_truncation,
};

#[cfg(feature = "testing")]
pub mod testing {
    use super::runner::HookResult;
    use super::sources::HookSourceId;
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
        time::Duration,
    };
    use tokio::sync::oneshot;
    type Watch = (PathBuf, String, oneshot::Sender<String>);
    static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
    type Pause = (PathBuf, oneshot::Sender<()>, oneshot::Receiver<()>);
    static OPERATOR_PAUSES: Mutex<Vec<Pause>> = Mutex::new(Vec::new());
    static SESSION_START_PAUSES: Mutex<Vec<Pause>> = Mutex::new(Vec::new());
    type WaitCap = (u64, PathBuf, Duration);
    static SESSION_START_WAIT_CAPS: Mutex<(u64, Vec<WaitCap>)> = Mutex::new((0, Vec::new()));
    type WaitingWatch = (PathBuf, tokio::sync::mpsc::UnboundedSender<()>);
    static STARTUP_WAITING_WATCHES: Mutex<Vec<WaitingWatch>> = Mutex::new(Vec::new());
    static STARTUP_SETTLED_WATCHES: Mutex<Vec<WaitingWatch>> = Mutex::new(Vec::new());

    pub struct SessionStartWaitCapGuard {
        id: u64,
    }

    impl Drop for SessionStartWaitCapGuard {
        fn drop(&mut self) {
            SESSION_START_WAIT_CAPS
                .lock()
                .unwrap()
                .1
                .retain(|(id, _, _)| *id != self.id);
        }
    }

    pub fn override_session_start_wait_cap(cwd: &Path, cap: Duration) -> SessionStartWaitCapGuard {
        let mut caps = SESSION_START_WAIT_CAPS.lock().unwrap();
        caps.0 += 1;
        let id = caps.0;
        caps.1.push((
            id,
            cwd.canonicalize().expect("an existing working directory"),
            cap,
        ));
        SessionStartWaitCapGuard { id }
    }

    pub(super) fn session_start_wait_cap(cwd: &Path) -> Option<Duration> {
        let cwd = cwd.canonicalize().ok()?;
        SESSION_START_WAIT_CAPS
            .lock()
            .unwrap()
            .1
            .iter()
            .rev()
            .find(|(_, path, _)| *path == cwd)
            .map(|(_, _, cap)| *cap)
    }

    pub struct SessionStartPause {
        entered: oneshot::Receiver<()>,
        release: Option<oneshot::Sender<()>>,
    }

    impl SessionStartPause {
        pub async fn entered(&mut self) {
            let _ = (&mut self.entered).await;
        }

        pub fn release(mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }

    pub fn pause_session_start(cwd: &Path) -> SessionStartPause {
        let (enter_tx, enter_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        SESSION_START_PAUSES.lock().unwrap().push((
            cwd.canonicalize().expect("an existing working directory"),
            enter_tx,
            release_rx,
        ));
        SessionStartPause {
            entered: enter_rx,
            release: Some(release_tx),
        }
    }

    pub(super) async fn wait_session_start(cwd: &Path) {
        let Ok(cwd) = cwd.canonicalize() else {
            return;
        };
        let pause = {
            let mut pauses = SESSION_START_PAUSES.lock().unwrap();
            let index = pauses.iter().position(|(path, _, _)| *path == cwd);
            index.map(|index| pauses.remove(index))
        };
        if let Some((_, entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    pub struct StartupWaitingWatch {
        cwd: PathBuf,
        waiting: tokio::sync::mpsc::UnboundedReceiver<()>,
    }

    impl StartupWaitingWatch {
        pub async fn next(&mut self) {
            let _ = self.waiting.recv().await;
        }
    }

    impl Drop for StartupWaitingWatch {
        fn drop(&mut self) {
            STARTUP_WAITING_WATCHES
                .lock()
                .unwrap()
                .retain(|(path, tx)| path != &self.cwd || !tx.is_closed());
        }
    }

    pub fn watch_startup_waiting(cwd: &Path) -> StartupWaitingWatch {
        let cwd = cwd.canonicalize().expect("an existing working directory");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        STARTUP_WAITING_WATCHES
            .lock()
            .unwrap()
            .push((cwd.clone(), tx));
        StartupWaitingWatch { cwd, waiting: rx }
    }

    pub(super) fn notify_startup_waiting(cwd: &Path) {
        let Ok(cwd) = cwd.canonicalize() else {
            return;
        };
        let mut watches = STARTUP_WAITING_WATCHES.lock().unwrap();
        watches.retain(|(path, tx)| {
            if *path == cwd {
                tx.send(()).is_ok()
            } else {
                !tx.is_closed()
            }
        });
    }

    pub struct StartupSettledWatch {
        cwd: PathBuf,
        settled: tokio::sync::mpsc::UnboundedReceiver<()>,
    }

    impl StartupSettledWatch {
        pub async fn next(&mut self) {
            let _ = self.settled.recv().await;
        }

        pub fn blocking_next(&mut self) {
            let _ = self.settled.blocking_recv();
        }
    }

    impl Drop for StartupSettledWatch {
        fn drop(&mut self) {
            STARTUP_SETTLED_WATCHES
                .lock()
                .unwrap()
                .retain(|(path, tx)| path != &self.cwd || !tx.is_closed());
        }
    }

    pub fn watch_startup_settled(cwd: &Path) -> StartupSettledWatch {
        let cwd = cwd.canonicalize().expect("an existing working directory");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        STARTUP_SETTLED_WATCHES
            .lock()
            .unwrap()
            .push((cwd.clone(), tx));
        StartupSettledWatch { cwd, settled: rx }
    }

    pub(super) fn notify_startup_settled(cwd: &Path) {
        let Ok(cwd) = cwd.canonicalize() else {
            return;
        };
        let mut watches = STARTUP_SETTLED_WATCHES.lock().unwrap();
        watches.retain(|(path, tx)| {
            if *path == cwd {
                tx.send(()).is_ok()
            } else {
                !tx.is_closed()
            }
        });
    }

    pub struct OperatorConsumedPause {
        entered: oneshot::Receiver<()>,
        release: Option<oneshot::Sender<()>>,
    }

    impl OperatorConsumedPause {
        pub async fn entered(&mut self) {
            let _ = (&mut self.entered).await;
        }

        pub fn release(mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }

    pub fn pause_operator_consumed(cwd: &Path) -> OperatorConsumedPause {
        let (enter_tx, enter_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        OPERATOR_PAUSES.lock().unwrap().push((
            cwd.canonicalize().expect("an existing working directory"),
            enter_tx,
            release_rx,
        ));
        OperatorConsumedPause {
            entered: enter_rx,
            release: Some(release_tx),
        }
    }

    pub(super) async fn wait_operator_consumed(cwd: &Path) {
        let Ok(cwd) = cwd.canonicalize() else {
            return;
        };
        let pause = {
            let mut pauses = OPERATOR_PAUSES.lock().unwrap();
            let index = pauses.iter().position(|(path, _, _)| *path == cwd);
            index.map(|index| pauses.remove(index))
        };
        if let Some((_, entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    pub struct SettledRun {
        settled: oneshot::Receiver<String>,
    }
    impl SettledRun {
        pub async fn settled(&mut self) -> String {
            (&mut self.settled)
                .await
                .unwrap_or_else(|_| "the watch was dropped".into())
        }
    }

    pub fn watch_settled(cwd: &Path, source: &str) -> SettledRun {
        let (settle, settled) = oneshot::channel();
        WATCHES.lock().unwrap().push((
            cwd.canonicalize().expect("an existing working directory"),
            source.to_owned(),
            settle,
        ));
        SettledRun { settled }
    }

    pub(super) fn settle(cwd: &Path, source: &HookSourceId, result: &HookResult) {
        let Ok(cwd) = cwd.canonicalize() else {
            return;
        };
        let source = source.to_string();
        let watch = {
            let mut watches = WATCHES.lock().unwrap();
            let index = watches
                .iter()
                .position(|(watched, held, _)| watched == &cwd && held == &source);
            index.map(|index| watches.swap_remove(index))
        };
        if let Some((_, _, settle)) = watch {
            let status = match result {
                HookResult::Success { .. } | HookResult::Callback(_) => "success".into(),
                HookResult::Retired => "retired".into(),
                HookResult::Blocked { reason } => format!("blocked: {reason}"),
                HookResult::Failed { reason, .. } => reason.clone(),
            };
            let _ = settle.send(status);
        }
    }
}

pub fn install(builder: &mut dim_agent_runtime::AgentBuilder) {
    crate::register_names(builder);
    builder.require_feature(
        dim_agent_runtime::Feature::new("Hooks")
            .timeline_recoverable_branches()
            .session("HooksSession", |names| {
                Ok(Box::new(runner::HooksSessionPlugin::new(names)?))
            })
            .branch("HooksBranch", |names| {
                Ok(Box::new(runner::HooksBranchPlugin::new(names)?))
            }),
    );
}
