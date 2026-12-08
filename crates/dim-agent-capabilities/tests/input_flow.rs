use crate::support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use dim_agent_capabilities::{defaults, timeline_tree::TimelineTree};
use dim_agent_runtime::SessionLines;
use dim_agent_runtime::testing::{MinimalHost, branch_events};
use dim_agent_runtime::{
    AgentBuilder, AgentConfig, AgentError, BoxFuture, Feature, LoopSnapshot, LoopState,
    MemoryTimelineStore, PublishCallback, QueryPage, QueryResult, QuerySpec, Result, Session,
    SessionConfig, StoredBranch, StoredEvent, TimelineKey, TimelineReadScope, TimelineStore,
    TimelineTrace,
};
use dim_agent_types::{AgentEvent, ContentBlock, EventKind, InputMessageData, InputMode};
use support::Events;
use tokio::sync::oneshot;

fn input(id: &str, text: &str) -> InputMessageData {
    InputMessageData {
        submission_id: Some(id.into()),
        ..InputMessageData::text(text, Some(InputMode::Queue))
    }
}

fn attached(id: &str, name: &str) -> InputMessageData {
    let mut message = input(id, name);
    message
        .user
        .as_mut()
        .unwrap()
        .content
        .push(ContentBlock::Attachment {
            text: format!("display {name}"),
            file_id: name.into(),
            name: name.into(),
            media_type: None,
            bytes: 17,
        });
    message
}

fn text_of(event: &AgentEvent) -> String {
    let EventKind::InputMessage(data) = &event.kind else {
        panic!("not an input: {event:?}");
    };
    match data.user.as_ref().map(|user| user.content.as_slice()) {
        Some([ContentBlock::Text { text }]) => text.clone(),
        other => panic!("unexpected input content: {other:?}"),
    }
}

async fn published_inputs(session: &Session) -> Vec<Arc<AgentEvent>> {
    branch_events(session, "main", ..)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event.kind, EventKind::InputMessage(_)))
        .collect()
}

struct Fixture {
    host: MinimalHost,
    session: Session,
}

async fn start(store: Arc<dyn TimelineStore>) -> Fixture {
    let mut builder = AgentBuilder::new(AgentConfig::default());
    builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(store));
    defaults::mock_hosts(&mut builder);
    defaults::install(&mut builder);
    let host = MinimalHost::start(&builder).await.unwrap();
    let session = host
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    Fixture { host, session }
}

fn memory() -> Arc<dyn TimelineStore> {
    Arc::new(MemoryTimelineStore::default())
}

async fn quiet() -> Fixture {
    use dim_agent_capabilities::{
        prompt_guide::PromptGuidePlugin,
        timeline_tree::{TimelineTreePlugin, TreeTimelinePlugin},
    };
    use rutis::host::{CtxHost, DynPlugin, Effect, Key, TypeKey};
    struct QuietLoopState(tokio::sync::watch::Sender<LoopSnapshot>);
    impl LoopState for QuietLoopState {
        fn state(&self) -> LoopSnapshot {
            LoopSnapshot::default()
        }
        fn watch(&self) -> tokio::sync::watch::Receiver<LoopSnapshot> {
            self.0.subscribe()
        }
    }
    struct QuietLoop(Key<dyn LoopState>);
    impl DynPlugin for QuietLoop {
        fn name(&self) -> &str {
            "QuietLoop"
        }
        fn injects(&self) -> Vec<TypeKey> {
            Vec::new()
        }
        fn apply<'a>(
            &'a self,
            ctx: &'a rutis::Ctx,
        ) -> rutis::host::BoxFuture<'a, rutis::Result<Effect>> {
            Box::pin(async move {
                ctx.provide_at(
                    self.0.clone(),
                    Arc::new(QuietLoopState(
                        tokio::sync::watch::channel(LoopSnapshot::default()).0,
                    )) as Arc<dyn LoopState>,
                )?;
                Ok(Effect::Done)
            })
        }
    }
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::register_names(&mut builder);
    builder.require_feature(
        Feature::new("TimelineTree")
            .session("TimelineTree", |names| {
                Ok(Box::new(TimelineTreePlugin::new(names)?))
            })
            .branch("TreeTimeline", |names| {
                Ok(Box::new(TreeTimelinePlugin::new(names)?))
            }),
    );
    builder.require_feature(Feature::new("Prompt").session("PromptGuide", |names| {
        Ok(Box::new(PromptGuidePlugin::new(names)?))
    }));
    builder.require_feature(
        Feature::new("QuietLoop")
            .branch("QuietLoop", |names| Ok(Box::new(QuietLoop(names.key()?)))),
    );
    builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(memory()));
    let host = MinimalHost::start(&builder).await.unwrap();
    let session = host
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    Fixture { host, session }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_commits_in_order_at_contiguous_sequences() {
    let Fixture { host, session } = start(memory()).await;
    let ids = ["test:one", "test:two", "test:three"];
    let events = session
        .inputs(
            vec![
                input(ids[0], "one"),
                input(ids[1], "two"),
                input(ids[2], "three"),
            ],
            "main",
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 3, "the batch returns one event per input");
    let first = events[0].sequence;
    for (index, event) in events.iter().enumerate() {
        assert_eq!(
            event.sequence,
            first + index as u64,
            "the batch's sequences are contiguous: {events:?}"
        );
        let EventKind::InputMessage(data) = &event.kind else {
            panic!("not an input: {event:?}");
        };
        assert_eq!(
            data.submission_id.as_deref(),
            Some(ids[index]),
            "the batch keeps the given order: {events:?}"
        );
        assert_eq!(text_of(event), ["one", "two", "three"][index]);
    }
    session.batch_end("main", first + 2).await.unwrap();
    for interior in [first, first + 1] {
        assert!(
            matches!(
                session.batch_end("main", interior).await,
                Err(AgentError::InvalidInput(_))
            ),
            "sequence {interior} is inside the batch"
        );
    }
    let history = branch_events(&session, "main", first..=first + 2)
        .await
        .unwrap();
    assert_eq!(
        history
            .iter()
            .map(|event| text_of(event))
            .collect::<Vec<_>>(),
        ["one", "two", "three"],
        "the published history holds the batch in order"
    );
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscriber_receives_the_batch_in_order_and_nothing_before_it_commits() {
    let store = Arc::new(GatedStore::default());
    let Fixture { host, session } = start(store.clone()).await;
    let (entered, release) = store.hold_second_input();
    let mut events = Events::follow(
        host.root(),
        &session,
        "main",
        session.sequence("main").unwrap(),
    )
    .await;
    let caller = session.clone();
    let submitting = tokio::spawn(async move {
        caller
            .inputs(
                vec![input("test:one", "one"), input("test:two", "two")],
                "main",
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), entered)
        .await
        .expect("the batch reaches the store")
        .expect("the store reports the held publication");
    assert!(
        published_inputs(&session).await.is_empty(),
        "no input is published before the batch's single publication"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), events.next())
            .await
            .is_err(),
        "the subscriber receives nothing before the batch commits"
    );
    release.send(()).unwrap();
    let returned = submitting.await.unwrap().unwrap();
    assert_eq!(returned.len(), 2);
    let mut received = Vec::new();
    while received.len() < 2 {
        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .expect("the subscriber receives the batch")
            .expect("the Session channel stays open");
        if matches!(event.kind, EventKind::InputMessage(_)) {
            received.push(event);
        }
    }
    assert_eq!(
        received
            .iter()
            .map(|event| text_of(event))
            .collect::<Vec<_>>(),
        ["one", "two"],
        "one subscriber receives the inputs in order"
    );
    assert_eq!(
        received
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![returned[0].sequence, returned[1].sequence]
    );
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_second_input_writes_nothing() {
    let Fixture { host, session } = start(memory()).await;
    let _tree = session.session_service::<TimelineTree>().unwrap();
    let before = session.sequence("main").unwrap();
    let invalid = InputMessageData {
        submission_id: Some("test:invalid".into()),
        ..InputMessageData::text("", Some(InputMode::Queue))
    };
    let error = session
        .inputs(vec![input("test:valid", "valid"), invalid], "main")
        .await;
    assert!(
        matches!(error, Err(AgentError::InvalidInput(_))),
        "an invalid input refuses the batch: {error:?}"
    );
    assert_eq!(
        session.sequence("main").unwrap(),
        before,
        "the valid input is not written either"
    );
    assert_eq!(session.lookup("main", "test:valid").await.unwrap(), None);
    assert!(published_inputs(&session).await.is_empty());
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_batch_is_refused() {
    let Fixture { host, session } = start(memory()).await;
    let _tree = session.session_service::<TimelineTree>().unwrap();
    let before = session.sequence("main").unwrap();
    let error = session.inputs(Vec::new(), "main").await;
    assert!(
        matches!(error, Err(AgentError::InvalidInput(_))),
        "an empty batch is invalid: {error:?}"
    );
    assert_eq!(session.sequence("main").unwrap(), before);
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conditional_input_replay_at_its_head_returns_the_committed_event() {
    let Fixture { host, session } = quiet().await;
    let _tree = session.session_service::<TimelineTree>().unwrap();
    let head = session.sequence("main").unwrap();
    let written = session
        .line_of("main")
        .unwrap()
        .context()
        .input_if_head(attached("test:replay", "one"), head)
        .await
        .unwrap()
        .expect("a standing head commits the input");
    assert_eq!(written.sequence, head + 2);
    session.batch_end("main", written.sequence).await.unwrap();
    let replay = session
        .line_of("main")
        .unwrap()
        .context()
        .input_if_head(attached("test:replay", "changed"), written.sequence)
        .await
        .unwrap()
        .expect("the committed input is returned");
    assert_eq!(replay.id, written.id, "the replay writes nothing");
    assert_eq!(session.sequence("main").unwrap(), written.sequence);
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_duplicate_submission_id_inside_the_batch_is_refused() {
    let Fixture { host, session } = start(memory()).await;
    let before = session.sequence("main").unwrap();
    let error = session
        .inputs(
            vec![input("test:same", "one"), input("test:same", "two")],
            "main",
        )
        .await;
    assert!(
        matches!(error, Err(AgentError::InvalidInput(_))),
        "one id twice is an invalid batch: {error:?}"
    );
    assert_eq!(session.sequence("main").unwrap(), before);
    assert_eq!(session.lookup("main", "test:same").await.unwrap(), None);
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_replay_returns_the_committed_events() {
    let Fixture { host, session } = start(memory()).await;
    let batch = || vec![attached("test:one", "one"), attached("test:two", "two")];
    let first = session.inputs(batch(), "main").await.unwrap();
    session.idle("main").await.unwrap();
    let _tree = session.session_service::<TimelineTree>().unwrap();
    let replay = session.inputs(batch(), "main").await.unwrap();
    assert_eq!(
        replay
            .iter()
            .map(|event| (event.id.clone(), event.sequence))
            .collect::<Vec<_>>(),
        first
            .iter()
            .map(|event| (event.id.clone(), event.sequence))
            .collect::<Vec<_>>(),
        "a replayed batch returns the existing events in order"
    );
    let history = branch_events(&session, "main", ..).await.unwrap();
    let facts: Vec<_> = history
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Extension(fact) if fact.key() == "attachments/referenced" => {
                Some((event.sequence, fact.data()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(facts.len(), 2);
    for ((sequence, fact), (input, file)) in facts.into_iter().zip(first.iter().zip(["one", "two"]))
    {
        assert_eq!(sequence + 1, input.sequence);
        assert_eq!(
            fact,
            &serde_json::json!({"inputId":input.id, "attachments":[{"blockIndex":1, "fileId":file, "name":file, "bytes":17}]})
        );
    }
    let inputs = published_inputs(&session).await;
    for id in ["test:one", "test:two"] {
        assert_eq!(
            inputs
                .iter()
                .filter(|event| {
                    matches!(&event.kind, EventKind::InputMessage(data)
                        if data.submission_id.as_deref() == Some(id))
                })
                .count(),
            1,
            "the replay writes nothing"
        );
    }
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_replay_fails_and_writes_nothing() {
    let Fixture { host, session } = start(memory()).await;
    let first = session
        .inputs(vec![input("test:one", "one")], "main")
        .await
        .unwrap();
    session.idle("main").await.unwrap();
    let before = session.sequence("main").unwrap();
    let error = session
        .inputs(
            vec![input("test:one", "one"), input("test:two", "two")],
            "main",
        )
        .await;
    assert!(
        matches!(error, Err(AgentError::PartialSubmission(ref uncommitted)) if uncommitted.contains("test:two")),
        "a partly committed batch fails with the uncommitted id: {error:?}"
    );
    assert_eq!(
        session.sequence("main").unwrap(),
        before,
        "the partial replay writes nothing"
    );
    assert_eq!(session.lookup("main", "test:two").await.unwrap(), None);
    assert_eq!(
        session
            .lookup("main", "test:one")
            .await
            .unwrap()
            .unwrap()
            .id,
        first[0].id,
        "the committed input is unchanged"
    );
    host.close().await.unwrap();
}

type DeletedGate = (oneshot::Sender<()>, oneshot::Receiver<Result<()>>);

#[derive(Default)]
struct GatedStore {
    memory: MemoryTimelineStore,
    armed: AtomicBool,
    inputs: AtomicUsize,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
    deleted_gate: Mutex<Option<DeletedGate>>,
    query_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    submission_queries: AtomicUsize,
}

impl GatedStore {
    fn hold_second_input(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, waiting) = oneshot::channel();
        let (release, held) = oneshot::channel();
        *self.entered.lock().unwrap() = Some(entered);
        *self.release.lock().unwrap() = Some(held);
        self.inputs.store(0, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
        (waiting, release)
    }

    fn hold_next_deleted(&self) -> (oneshot::Receiver<()>, oneshot::Sender<Result<()>>) {
        let (entered, waiting) = oneshot::channel();
        let (release, held) = oneshot::channel();
        *self.deleted_gate.lock().unwrap() = Some((entered, held));
        (waiting, release)
    }
}

impl TimelineStore for GatedStore {
    fn create_session<'a>(
        &'a self,
        session_id: &'a str,
        config: &'a SessionConfig,
    ) -> BoxFuture<'a, Result<()>> {
        self.memory.create_session(session_id, config)
    }
    fn rollback_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<()>> {
        self.memory.rollback_session(session_id)
    }
    fn release_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<()>> {
        self.memory.release_session(session_id)
    }
    fn session_config<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<SessionConfig>>> {
        self.memory.session_config(session_id)
    }
    fn branches<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Result<Vec<StoredBranch>>> {
        self.memory.branches(session_id)
    }
    fn head<'a>(&'a self, key: &'a TimelineKey) -> BoxFuture<'a, Result<u64>> {
        self.memory.head(key)
    }
    fn append(
        &self,
        key: TimelineKey,
        events: Vec<StoredEvent>,
        publish: PublishCallback,
    ) -> Result<()> {
        if self.armed.load(Ordering::SeqCst) {
            let count = events
                .iter()
                .filter(|stored| matches!(stored.event.kind, EventKind::InputMessage(_)))
                .count();
            let total = self.inputs.fetch_add(count, Ordering::SeqCst) + count;
            if total >= 2 {
                let gate = self
                    .entered
                    .lock()
                    .unwrap()
                    .take()
                    .zip(self.release.lock().unwrap().take());
                if let Some((entered, release)) = gate {
                    self.armed.store(false, Ordering::SeqCst);
                    return self.memory.append(
                        key,
                        events,
                        Box::new(move |result| {
                            tokio::spawn(async move {
                                let _ = entered.send(());
                                let _ = release.await;
                                publish(result);
                            });
                        }),
                    );
                }
            }
        }
        if events
            .iter()
            .any(|stored| matches!(stored.event.kind, EventKind::InputDeleted(_)))
            && let Some((entered, release)) = self.deleted_gate.lock().unwrap().take()
        {
            return self.memory.append(
                key,
                events,
                Box::new(move |result| {
                    tokio::spawn(async move {
                        let _ = entered.send(());
                        let outcome = release.await.unwrap_or(result);
                        publish(outcome);
                    });
                }),
            );
        }
        self.memory.append(key, events, publish)
    }
    fn batch_end<'a>(&'a self, key: &'a TimelineKey, sequence: u64) -> BoxFuture<'a, Result<()>> {
        self.memory.batch_end(key, sequence)
    }
    fn query<'a>(
        &'a self,
        scope: &'a TimelineReadScope,
        query: &'a QuerySpec,
        page: Option<&'a QueryPage>,
    ) -> BoxFuture<'a, Result<QueryResult>> {
        let submission = matches!(
            &query.filter,
            Some(dim_agent_runtime::QueryFilter::And { conditions })
                if conditions.iter().any(|condition| matches!(condition,
                    dim_agent_runtime::QueryFilter::Compare {
                        left: dim_agent_runtime::QueryOperand::Field { path }, ..
                    } | dim_agent_runtime::QueryFilter::In {
                        value: dim_agent_runtime::QueryOperand::Field { path }, ..
                    } if path == "data.submission_id"))
        );
        if submission {
            self.submission_queries.fetch_add(1, Ordering::SeqCst);
        }
        let gate = submission
            .then(|| self.query_gate.lock().unwrap().take())
            .flatten();
        Box::pin(async move {
            let result = self.memory.query(scope, query, page).await;
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.await;
            }
            result
        })
    }
    fn trace<'a>(
        &'a self,
        key: &'a TimelineKey,
        sequence: u64,
    ) -> BoxFuture<'a, Result<Option<TimelineTrace>>> {
        self.memory.trace(key, sequence)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_batches_recheck_submissions_before_the_atomic_commit() {
    for partial in [false, true] {
        let store = Arc::new(GatedStore::default());
        let Fixture { host, session } = start(store.clone()).await;
        let (entered, waiting) = oneshot::channel();
        let (release, held) = oneshot::channel();
        *store.query_gate.lock().unwrap() = Some((entered, held));
        let reader = session.clone();
        let delayed = tokio::spawn(async move {
            reader
                .inputs(
                    vec![input("test:one", "one"), input("test:two", "two")],
                    "main",
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .unwrap()
            .unwrap();
        let mut batch = vec![input("test:one", "one")];
        if !partial {
            batch.push(input("test:two", "two"));
        }
        let winner = session.inputs(batch, "main").await.unwrap();
        release.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(10), delayed)
            .await
            .unwrap()
            .unwrap();
        if partial {
            assert!(matches!(result, Err(AgentError::PartialSubmission(_))));
            assert!(
                session.lookup("main", "test:two").await.unwrap().is_none(),
                "a stale read cannot partially append a batch"
            );
        } else {
            assert_eq!(
                result
                    .unwrap()
                    .iter()
                    .map(|event| &event.id)
                    .collect::<Vec<_>>(),
                winner.iter().map(|event| &event.id).collect::<Vec<_>>(),
                "a concurrent replay returns the committed batch"
            );
        }
        assert_eq!(
            published_inputs(&session).await.len(),
            winner.len(),
            "a stale submission read never duplicates an input"
        );
        host.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_replay_preserves_caller_order_and_detects_historical_ambiguity() {
    let store = Arc::new(GatedStore::default());
    let Fixture { host, session } = start(store.clone()).await;
    store.submission_queries.store(0, Ordering::SeqCst);
    let committed = session
        .inputs(
            vec![
                input("test:first", "first"),
                input("test:second", "second"),
                input("test:third", "third"),
            ],
            "main",
        )
        .await
        .unwrap();
    assert_eq!(
        store.submission_queries.load(Ordering::SeqCst),
        1,
        "a multi-input batch checks all submission ids in one query"
    );
    let reversed = session
        .inputs(
            vec![
                input("test:third", "third"),
                input("test:first", "first"),
                input("test:second", "second"),
            ],
            "main",
        )
        .await
        .unwrap();
    assert_eq!(
        reversed
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [
            committed[2].sequence,
            committed[0].sequence,
            committed[1].sequence,
        ],
        "a replayed batch returns committed inputs in the caller's order"
    );
    let timeline = session.line_of("main").unwrap().timeline().clone();
    timeline
        .append(EventKind::InputMessage(input("test:dup", "one")).into())
        .unwrap();
    timeline
        .append(EventKind::InputMessage(input("test:dup", "two")).into())
        .unwrap();
    let error = session
        .inputs(
            vec![
                input("test:first", "first"),
                input("test:dup", "one"),
                input("test:new", "new"),
            ],
            "main",
        )
        .await;
    assert!(
        matches!(error, Err(AgentError::AmbiguousSubmission(ref id)) if id == "test:dup"),
        "a duplicate historical submission id fails the batch with ambiguity: {error:?}"
    );
    assert!(
        session.lookup("main", "test:new").await.unwrap().is_none(),
        "an ambiguous batch commits nothing"
    );
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_non_input_writes_do_not_retry_submission_checks_while_input_if_head_moves() {
    let store = Arc::new(GatedStore::default());
    let Fixture { host, session } = start(store.clone()).await;
    let timeline = session.line_of("main").unwrap().timeline().clone();
    let text_delta = |n: u32| {
        EventKind::Text(dim_agent_types::TextData {
            turn_id: "turn-stream".into(),
            request_id: "req-stream".into(),
            delta: format!("chunk-{n}"),
        })
        .into()
    };

    store.submission_queries.store(0, Ordering::SeqCst);
    let (entered, waiting) = oneshot::channel();
    let (release, held) = oneshot::channel();
    *store.query_gate.lock().unwrap() = Some((entered, held));
    let writer = session.clone();
    let single = tokio::spawn(async move {
        writer
            .input(input("test:stream-single", "hello"), "main")
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .unwrap()
        .unwrap();
    for n in 0..5 {
        timeline.append(text_delta(n)).unwrap();
    }
    release.send(()).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), single)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(text_of(&event), "hello");
    assert_eq!(
        store.submission_queries.load(Ordering::SeqCst),
        1,
        "non-input streaming events must not trigger a submission re-query"
    );

    store.submission_queries.store(0, Ordering::SeqCst);
    let (entered, waiting) = oneshot::channel();
    let (release, held) = oneshot::channel();
    *store.query_gate.lock().unwrap() = Some((entered, held));
    let writer = session.clone();
    let batch = tokio::spawn(async move {
        writer
            .inputs(
                vec![
                    input("test:stream-batch-1", "b1"),
                    input("test:stream-batch-2", "b2"),
                ],
                "main",
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .unwrap()
        .unwrap();
    for n in 5..10 {
        timeline.append(text_delta(n)).unwrap();
    }
    release.send(()).unwrap();
    let committed = tokio::time::timeout(Duration::from_secs(10), batch)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(committed.len(), 2);
    assert_eq!(
        store.submission_queries.load(Ordering::SeqCst),
        1,
        "non-input streaming events must not retry batch submission checks"
    );

    let head = timeline.committed();
    let (entered, waiting) = oneshot::channel();
    let (release, held) = oneshot::channel();
    *store.query_gate.lock().unwrap() = Some((entered, held));
    let writer = session.clone();
    let conditional = tokio::spawn(async move {
        writer
            .line_of("main")
            .unwrap()
            .context()
            .input_if_head(input("test:stream-moved", "moved"), head)
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .unwrap()
        .unwrap();
    timeline.append(text_delta(10)).unwrap();
    release.send(()).unwrap();
    let moved = tokio::time::timeout(Duration::from_secs(10), conditional)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        moved.is_none(),
        "input_if_head must still return None when any event moves the head"
    );
    assert!(
        session
            .lookup("main", "test:stream-moved")
            .await
            .unwrap()
            .is_none()
    );
    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plain_withdrawal_waits_for_publication_without_missing_its_wakeup() {
    use dim_agent_capabilities::{
        input_queue::{InputQueue, InputQueuePlugin, PendingRequest, Withdrawal},
        prompt_guide::PromptGuidePlugin,
        timeline_tree::{TimelineTreePlugin, TreeTimelinePlugin},
    };
    use dim_agent_types::InputWithdrawData;
    use rutis::host::{CtxHost, DynPlugin, Effect, Key, TypeKey};

    struct QuietLoopState(tokio::sync::watch::Sender<LoopSnapshot>);
    impl LoopState for QuietLoopState {
        fn state(&self) -> LoopSnapshot {
            LoopSnapshot::default()
        }
        fn watch(&self) -> tokio::sync::watch::Receiver<LoopSnapshot> {
            self.0.subscribe()
        }
    }
    struct QuietLoop(Key<dyn LoopState>);
    impl DynPlugin for QuietLoop {
        fn name(&self) -> &str {
            "QuietLoop"
        }
        fn injects(&self) -> Vec<TypeKey> {
            Vec::new()
        }
        fn apply<'a>(
            &'a self,
            ctx: &'a rutis::Ctx,
        ) -> rutis::host::BoxFuture<'a, rutis::Result<Effect>> {
            Box::pin(async move {
                ctx.provide_at(
                    self.0.clone(),
                    Arc::new(QuietLoopState(
                        tokio::sync::watch::channel(LoopSnapshot::default()).0,
                    )) as Arc<dyn LoopState>,
                )?;
                Ok(Effect::Done)
            })
        }
    }

    let store = Arc::new(GatedStore::default());
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::register_names(&mut builder);
    builder.require_feature(
        Feature::new("TimelineTree")
            .session("TimelineTree", |names| {
                Ok(Box::new(TimelineTreePlugin::new(names)?))
            })
            .branch("TreeTimeline", |names| {
                Ok(Box::new(TreeTimelinePlugin::new(names)?))
            }),
    );
    builder.require_feature(Feature::new("Prompt").session("PromptGuide", |names| {
        Ok(Box::new(PromptGuidePlugin::new(names)?))
    }));
    builder.require_feature(Feature::new("InputQueue").branch("InputQueue", |names| {
        Ok(Box::new(InputQueuePlugin::new(names)?))
    }));
    builder.require_feature(
        Feature::new("QuietLoop")
            .branch("QuietLoop", |names| Ok(Box::new(QuietLoop(names.key()?)))),
    );
    builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(store.clone()));
    let host = MinimalHost::start(&builder).await.unwrap();
    let session = host
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    let queue = session
        .line("main")
        .and_then(|owner| owner.service::<InputQueue>())
        .unwrap();
    let timeline = session.line_of("main").unwrap().timeline().clone();

    session
        .input(input("test:withdraw-start", "hold the queue"), "main")
        .await
        .unwrap();
    let delayed = session
        .input(input("test:withdraw-delayed", "delayed"), "main")
        .await
        .unwrap();
    assert!(
        queue
            .pending(PendingRequest {
                input_id: delayed.id.clone(),
                published_cutoff: Some(delayed.sequence),
            })
            .await
            .unwrap()
            .pending
    );

    let (entered, release) = store.hold_next_deleted();
    let withdrawing = tokio::spawn({
        let queue = queue.clone();
        let input_id = delayed.id.clone();
        async move {
            queue
                .withdraw(InputWithdrawData {
                    input_id,
                    reason: None,
                    steer: None,
                })
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !withdrawing.is_finished(),
        "plain withdrawal must wait until input/deleted is published"
    );
    release.send(Ok(())).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), withdrawing)
        .await
        .expect("withdrawal wakes when publication finishes with no later events")
        .unwrap()
        .unwrap();
    let Withdrawal::Deleted { sequence } = outcome.withdrawal else {
        panic!("expected Deleted, got {:?}", outcome.withdrawal);
    };
    assert!(timeline.sequence() >= sequence);

    let mut raced = Vec::new();
    for i in 0..25 {
        raced.push(
            session
                .input(input(&format!("test:withdraw-race-{i}"), "race"), "main")
                .await
                .unwrap(),
        );
    }
    for item in raced {
        let (entered, release) = store.hold_next_deleted();
        tokio::spawn(async move {
            let _ = entered.await;
            let _ = release.send(Ok(()));
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            queue.withdraw(InputWithdrawData {
                input_id: item.id.clone(),
                reason: None,
                steer: None,
            }),
        )
        .await
        .expect("racing publication must never lose a withdrawal wakeup")
        .unwrap();
        assert!(matches!(outcome.withdrawal, Withdrawal::Deleted { .. }));
    }

    let failing = session
        .input(input("test:withdraw-fail", "fail"), "main")
        .await
        .unwrap();
    let (entered, release) = store.hold_next_deleted();
    let failed = tokio::spawn({
        let queue = queue.clone();
        let input_id = failing.id.clone();
        async move {
            queue
                .withdraw(InputWithdrawData {
                    input_id,
                    reason: None,
                    steer: None,
                })
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    release
        .send(Err(AgentError::Storage("disk full".into())))
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), failed)
        .await
        .expect("storage failure wakes a waiting withdrawal")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(error, AgentError::PublicationUnknown(_)),
        "storage failure reports unknown publication: {error:?}"
    );
    assert!(
        session.close().await.is_err(),
        "closing the Session after a storage fault surfaces that fault"
    );
    assert!(
        host.close().await.is_ok(),
        "a host whose faulted Session already closed shuts down cleanly"
    );
}

struct RecordingHeldModel {
    entered: Arc<tokio::sync::Notify>,
    released: Arc<AtomicBool>,
    release: Arc<tokio::sync::Notify>,
    requests: Arc<Mutex<Vec<Arc<dim_agent_types::ModelRequest>>>>,
}

impl dim_agent_capabilities::host::ModelDriver for RecordingHeldModel {
    fn invoke(
        &self,
        request: Arc<dim_agent_types::ModelRequest>,
        connection: dim_agent_capabilities::host::ModelConnection,
        cancel: tokio_util::sync::CancellationToken,
    ) -> dim_agent_capabilities::host::HostFuture<'_, dim_agent_capabilities::host::ModelStream>
    {
        let entered = self.entered.clone();
        let released = self.released.clone();
        let release = self.release.clone();
        self.requests.lock().unwrap().push(request.clone());
        Box::pin(async move {
            if !released.load(Ordering::SeqCst) {
                entered.notify_one();
                let notified = release.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !released.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = notified => {}
                        _ = cancel.cancelled() => {
                            return Err(dim_agent_capabilities::host::HostError::Cancelled(
                                "held model cancelled".into(),
                            ));
                        }
                    }
                }
            }
            dim_agent_capabilities::adapters::EchoModel
                .invoke(request, connection, cancel)
                .await
        })
    }
}

fn user_text_input(text: &str) -> dim_agent_types::UserInput {
    dim_agent_types::UserInput {
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn request_user_texts(request: &dim_agent_types::ModelRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .filter(|message| message.role == dim_agent_types::Role::User)
        .map(|message| match &message.content {
            dim_agent_types::MessageContent::Text(text) => text.clone(),
            dim_agent_types::MessageContent::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    dim_agent_types::MessagePart::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_input_update_replaces_content_enforces_revision_and_replays_operation_id() {
    use dim_agent_capabilities::input_queue::{InputQueue, InputUpdateStatus, Withdrawal};
    use dim_agent_types::{InputBlock, InputHandover, InputUpdateData, InputWithdrawData};

    let entered = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingHeldModel {
        entered: entered.clone(),
        released: released.clone(),
        release: release.clone(),
        requests: requests.clone(),
    });
    let mut builder = AgentBuilder::new(AgentConfig::default());
    builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(memory()));
    defaults::mock_hosts_with_model(
        &mut builder,
        dim_agent_capabilities::history::HistoryRenderer::default(),
        model,
    );
    defaults::install(&mut builder);
    dim_agent_capabilities::recall::install(&mut builder);
    let host = MinimalHost::start(&builder).await.unwrap();
    let session = host
        .create_session(
            SessionConfig {
                tools: None,
                permission_policy: dim_agent_runtime::PermissionPolicy {
                    preset: dim_agent_runtime::PermissionPreset::FullAccess,
                    ..Default::default()
                },
                ..Default::default()
            },
            Default::default(),
        )
        .await
        .unwrap();

    let driving = session
        .input(input("test:driving", "drive first turn"), "main")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("first turn reaches held model");

    let open_turn_id = branch_events(&session, "main", ..)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match &event.kind {
            EventKind::TurnStart(data) => Some(data.turn_id.clone()),
            _ => None,
        })
        .expect("open turn id");

    let first = session
        .input(input("test:first", "original-secret-alpha"), "main")
        .await
        .unwrap();
    let second = session
        .input(input("test:second", "second queued"), "main")
        .await
        .unwrap();
    let third = session
        .input(input("test:third", "third queued"), "main")
        .await
        .unwrap();
    let non_user = session
        .input(
            InputMessageData {
                blocks: vec![InputBlock::Raw {
                    text: "<dim-note>automation</dim-note>".into(),
                    key: None,
                    retire: false,
                }],
                mode: Some(InputMode::Queue),
                ..Default::default()
            },
            "main",
        )
        .await
        .unwrap();
    let handover = session
        .input(
            InputMessageData {
                user: Some(user_text_input("handover payload")),
                mode: Some(InputMode::Queue),
                handover: Some(InputHandover {
                    turn_id: open_turn_id,
                    request_id: "req-1".into(),
                }),
                ..Default::default()
            },
            "main",
        )
        .await
        .unwrap();
    let steer = session
        .input(
            InputMessageData::text("applied steer", Some(InputMode::Steer)),
            "main",
        )
        .await
        .unwrap();

    let queue = session
        .line("main")
        .and_then(|owner| owner.service::<InputQueue>())
        .unwrap();

    let edit1 = queue
        .update(InputUpdateData {
            input_id: first.id.clone(),
            user: user_text_input("revised-beta-1"),
            operation_id: Some("op-1".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    let InputUpdateStatus::Updated {
        input_id: edit1_id,
        sequence: edit1_seq,
        update_sequence: edit1_update_seq,
        revision: edit1_rev,
    } = edit1.update
    else {
        panic!("expected Updated, got {edit1:?}");
    };
    assert_eq!(edit1_id, first.id);
    assert_eq!(edit1_seq, first.sequence);
    assert_eq!(edit1_rev, 1);
    assert!(edit1_update_seq > first.sequence);

    let replay_held = queue
        .update(InputUpdateData {
            input_id: first.id.clone(),
            user: user_text_input("ignored on replay"),
            operation_id: Some("op-1".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    assert_eq!(
        replay_held.update,
        InputUpdateStatus::Updated {
            input_id: first.id.clone(),
            sequence: first.sequence,
            update_sequence: edit1_update_seq,
            revision: 1,
        }
    );

    let conflict = queue
        .update(InputUpdateData {
            input_id: first.id.clone(),
            user: user_text_input("stale overwrite"),
            operation_id: Some("op-stale".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    assert_eq!(
        conflict.update,
        InputUpdateStatus::Conflict {
            input_id: first.id.clone(),
            sequence: first.sequence,
            revision: 1,
        }
    );

    let edit2 = queue
        .update(InputUpdateData {
            input_id: first.id.clone(),
            user: user_text_input("revised-gamma-final"),
            operation_id: Some("op-2".into()),
            expected_revision: Some(1),
        })
        .await
        .unwrap();
    let InputUpdateStatus::Updated {
        update_sequence: edit2_update_seq,
        revision: edit2_rev,
        ..
    } = edit2.update
    else {
        panic!("expected second Updated, got {edit2:?}");
    };
    assert_eq!(edit2_rev, 2);

    let withdrawn = queue
        .withdraw(InputWithdrawData {
            input_id: second.id.clone(),
            reason: None,
            steer: None,
        })
        .await
        .unwrap();
    assert!(matches!(withdrawn.withdrawal, Withdrawal::Deleted { .. }));

    for rejected_id in [
        driving.id.as_str(),
        steer.id.as_str(),
        non_user.id.as_str(),
        handover.id.as_str(),
        second.id.as_str(),
        "unknown-input-id",
    ] {
        let reply = queue
            .update(InputUpdateData {
                input_id: rejected_id.into(),
                user: user_text_input("should not apply"),
                operation_id: None,
                expected_revision: None,
            })
            .await
            .unwrap();
        assert_eq!(
            reply.update,
            InputUpdateStatus::NotHeld {
                input_id: rejected_id.into(),
            },
            "input {rejected_id} must not be editable"
        );
    }

    released.store(true, Ordering::SeqCst);
    release.notify_waiters();
    session.idle("main").await.unwrap();

    let recorded = requests.lock().unwrap().clone();
    let final_texts = request_user_texts(recorded.last().expect("final model request"));
    assert!(
        final_texts.iter().any(|text| text == "revised-gamma-final"),
        "model must receive revision-2 text: {final_texts:?}"
    );
    assert!(
        !final_texts
            .iter()
            .any(|text| text == "original-secret-alpha" || text == "revised-beta-1"),
        "superseded text must not reach model context: {final_texts:?}"
    );
    let pos_first = final_texts
        .iter()
        .position(|text| text == "revised-gamma-final")
        .expect("edited first input position");
    let pos_third = final_texts
        .iter()
        .position(|text| text == "third queued")
        .expect("third input position");
    assert!(
        pos_first < pos_third,
        "editing held input preserves original queue position: {final_texts:?}"
    );

    let after_consume = queue
        .update(InputUpdateData {
            input_id: first.id.clone(),
            user: user_text_input("too late"),
            operation_id: Some("op-late".into()),
            expected_revision: Some(2),
        })
        .await
        .unwrap();
    assert_eq!(
        after_consume.update,
        InputUpdateStatus::NotHeld {
            input_id: first.id.clone(),
        }
    );

    let replay_after_consume = queue
        .update(InputUpdateData {
            input_id: first.id.clone(),
            user: user_text_input("replayed after consume"),
            operation_id: Some("op-2".into()),
            expected_revision: None,
        })
        .await
        .unwrap();
    assert_eq!(
        replay_after_consume.update,
        InputUpdateStatus::Updated {
            input_id: first.id.clone(),
            sequence: first.sequence,
            update_sequence: edit2_update_seq,
            revision: 2,
        }
    );

    let events = branch_events(&session, "main", ..).await.unwrap();
    let updated_count = events
        .iter()
        .filter(|event| {
            matches!(&event.kind, EventKind::InputUpdated(data) if data.input_id == first.id)
        })
        .count();
    assert_eq!(updated_count, 2);

    let recall_hit = session
        .input(
            input(
                "test:recall-hit",
                r#"tool:recall {"about":"revised-gamma-final"}"#,
            ),
            "main",
        )
        .await
        .unwrap();
    assert!(recall_hit.sequence > third.sequence);
    session.idle("main").await.unwrap();
    let recall_events = branch_events(&session, "main", ..).await.unwrap();
    let recall_output = recall_events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            EventKind::ToolResult(data) => data.results.first().map(|r| match &r.result.content {
                dim_agent_types::ToolContent::Text(text) => text.clone(),
                dim_agent_types::ToolContent::Blocks(_) => String::new(),
            }),
            _ => None,
        })
        .expect("recall tool result");
    assert!(
        recall_output.contains("revised-gamma-final"),
        "recall must find edited text: {recall_output}"
    );
    assert!(
        !recall_output.contains("original-secret-alpha"),
        "recall must replace superseded text: {recall_output}"
    );

    host.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_input_update_recovers_revisions_replays_and_unsettled_commands_across_restart() {
    use dim_agent_capabilities::{
        input_queue::{InputMethodsPlugin, InputQueue, InputQueuePlugin, InputUpdateStatus},
        methods::SessionMethodsPlugin,
        prompt_guide::PromptGuidePlugin,
        timeline_tree::{TimelineTreePlugin, TreeTimelinePlugin},
    };
    use dim_agent_types::{InputUpdateData, TurnStartData};
    use rutis::host::{CtxHost, DynPlugin, Effect, Key, TypeKey};

    struct QuietLoopState(tokio::sync::watch::Sender<LoopSnapshot>);
    impl LoopState for QuietLoopState {
        fn state(&self) -> LoopSnapshot {
            LoopSnapshot::default()
        }
        fn watch(&self) -> tokio::sync::watch::Receiver<LoopSnapshot> {
            self.0.subscribe()
        }
    }
    struct QuietLoop(Key<dyn LoopState>);
    impl DynPlugin for QuietLoop {
        fn name(&self) -> &str {
            "QuietLoop"
        }
        fn injects(&self) -> Vec<TypeKey> {
            Vec::new()
        }
        fn apply<'a>(
            &'a self,
            ctx: &'a rutis::Ctx,
        ) -> rutis::host::BoxFuture<'a, rutis::Result<Effect>> {
            Box::pin(async move {
                ctx.provide_at(
                    self.0.clone(),
                    Arc::new(QuietLoopState(
                        tokio::sync::watch::channel(LoopSnapshot::default()).0,
                    )) as Arc<dyn LoopState>,
                )?;
                Ok(Effect::Done)
            })
        }
    }

    let store = Arc::new(MemoryTimelineStore::default());
    let mut quiet_builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::register_names(&mut quiet_builder);
    quiet_builder.require_feature(
        Feature::new("TimelineTree")
            .session("TimelineTree", |names| {
                Ok(Box::new(TimelineTreePlugin::new(names)?))
            })
            .branch("TreeTimeline", |names| {
                Ok(Box::new(TreeTimelinePlugin::new(names)?))
            }),
    );
    quiet_builder.require_feature(Feature::new("Prompt").session("PromptGuide", |names| {
        Ok(Box::new(PromptGuidePlugin::new(names)?))
    }));
    quiet_builder.require_feature(
        Feature::new("SessionMethods").session("SessionMethods", SessionMethodsPlugin::part),
    );
    quiet_builder.require_feature(
        Feature::new("InputQueue")
            .session("InputMethods", |names| {
                Ok(Box::new(InputMethodsPlugin::new(names)?))
            })
            .branch("InputQueue", |names| {
                Ok(Box::new(InputQueuePlugin::new(names)?))
            }),
    );
    quiet_builder.require_feature(
        Feature::new("QuietLoop")
            .branch("QuietLoop", |names| Ok(Box::new(QuietLoop(names.key()?)))),
    );
    quiet_builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(store.clone()));

    let host1 = MinimalHost::start(&quiet_builder).await.unwrap();
    let session1 = host1
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    let session_id = session1.id().to_owned();
    let timeline1 = session1.line_of("main").unwrap().timeline().clone();
    let started = timeline1
        .append(
            EventKind::TurnStart(TurnStartData {
                turn_id: "turn-before-crash".into(),
            })
            .into(),
        )
        .unwrap();
    timeline1.published(started.sequence).await.unwrap();

    let held = session1
        .input(input("test:restart-held", "before restart"), "main")
        .await
        .unwrap();
    let queue1 = session1
        .line("main")
        .and_then(|owner| owner.service::<InputQueue>())
        .unwrap();
    let first_edit = queue1
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("v1 before restart"),
            operation_id: Some("op-restart-1".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    let InputUpdateStatus::Updated {
        update_sequence: rev1_seq,
        revision: 1,
        ..
    } = first_edit.update
    else {
        panic!("expected rev 1 edit, got {first_edit:?}");
    };

    host1.close().await.unwrap();

    let key = TimelineKey {
        session_id: session_id.clone(),
        branch_id: "main".into(),
    };
    let before_reopen = store.head(&key).await.unwrap();
    let unsettled_seq = before_reopen + 1;
    let stale_seq = before_reopen + 2;
    let inject = vec![
        StoredEvent {
            event: Arc::new(AgentEvent {
                id: "cmd-unsettled".into(),
                sequence: unsettled_seq,
                create_at: 100,
                tags: None,
                parent_call_id: None,
                kind: EventKind::InputUpdate(InputUpdateData {
                    input_id: held.id.clone(),
                    user: user_text_input("v2 recovered on restart"),
                    operation_id: Some("op-restart-2".into()),
                    expected_revision: Some(1),
                }),
            }),
            batch_end: unsettled_seq,
            trace: None,
        },
        StoredEvent {
            event: Arc::new(AgentEvent {
                id: "cmd-stale".into(),
                sequence: stale_seq,
                create_at: 101,
                tags: None,
                parent_call_id: None,
                kind: EventKind::InputUpdate(InputUpdateData {
                    input_id: held.id.clone(),
                    user: user_text_input("must be rejected as stale"),
                    operation_id: Some("op-restart-stale".into()),
                    expected_revision: Some(0),
                }),
            }),
            batch_end: stale_seq,
            trace: None,
        },
    ];
    let (done_tx, done_rx) = oneshot::channel();
    store
        .append(
            key,
            inject,
            Box::new(move |result| {
                let _ = done_tx.send(result);
            }),
        )
        .unwrap();
    done_rx.await.unwrap().unwrap();

    let requests2 = Arc::new(Mutex::new(Vec::new()));
    let model2 = Arc::new(RecordingHeldModel {
        entered: Arc::new(tokio::sync::Notify::new()),
        released: Arc::new(AtomicBool::new(true)),
        release: Arc::new(tokio::sync::Notify::new()),
        requests: requests2.clone(),
    });
    let mut full_builder = AgentBuilder::new(AgentConfig::default());
    full_builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(store.clone()));
    defaults::mock_hosts_with_model(
        &mut full_builder,
        dim_agent_capabilities::history::HistoryRenderer::default(),
        model2,
    );
    defaults::install(&mut full_builder);
    let host2 = MinimalHost::start(&full_builder).await.unwrap();
    let session2 = host2
        .restore_session(session_id.clone(), Default::default())
        .await
        .unwrap();
    session2.idle("main").await.unwrap();

    let recorded2 = requests2.lock().unwrap().clone();
    assert!(
        recorded2.iter().any(|req| request_user_texts(req)
            .iter()
            .any(|t| t == "v2 recovered on restart")),
        "unsettled update must settle before queue release on restart"
    );
    assert!(
        !recorded2.iter().any(|req| {
            request_user_texts(req)
                .iter()
                .any(|t| t == "must be rejected as stale")
        }),
        "stale uncommitted update must not apply on restart"
    );

    let queue2 = session2
        .line("main")
        .and_then(|owner| owner.service::<InputQueue>())
        .unwrap();
    let replay1 = queue2
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("replay op-1 after restart"),
            operation_id: Some("op-restart-1".into()),
            expected_revision: None,
        })
        .await
        .unwrap();
    assert_eq!(
        replay1.update,
        InputUpdateStatus::Updated {
            input_id: held.id.clone(),
            sequence: held.sequence,
            update_sequence: rev1_seq,
            revision: 1,
        }
    );
    let replay2 = queue2
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("replay op-2 after restart"),
            operation_id: Some("op-restart-2".into()),
            expected_revision: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        replay2.update,
        InputUpdateStatus::Updated {
            revision: 2,
            sequence,
            ..
        } if sequence == held.sequence
    ));
    host2.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_input_update_runs_submit_checks_and_gates_warnings_to_fresh_commits() {
    use dim_agent_capabilities::input_queue::{
        CheckSubmission, InputQueue, InputUpdateStatus, SubmitCheckReply, SubmitCheckRequest,
        SubmitChecks, SubmitEntry,
    };
    use dim_agent_types::{InputUpdateData, SubmitWarning};

    struct ToggleCheck {
        entries: Arc<Mutex<Vec<SubmitEntry>>>,
        block: Arc<AtomicBool>,
    }

    impl CheckSubmission for ToggleCheck {
        fn check(
            &self,
            request: SubmitCheckRequest,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> dim_agent_capabilities::host::HostFuture<'_, SubmitCheckReply> {
            self.entries.lock().unwrap().push(request.entry);
            let blocked = self.block.load(Ordering::SeqCst);
            Box::pin(async move {
                if request.entry == SubmitEntry::Update && blocked {
                    return Ok(SubmitCheckReply::Block {
                        message: "edit blocked by policy".into(),
                    });
                }
                if request.entry == SubmitEntry::Update {
                    return Ok(SubmitCheckReply::Proceed {
                        blocks: vec![
                            "<dim-hooks kind=\"prompt-submit\">checked update</dim-hooks>".into(),
                        ],
                        warnings: vec!["update warning".into()],
                    });
                }
                Ok(SubmitCheckReply::Proceed {
                    blocks: Vec::new(),
                    warnings: Vec::new(),
                })
            })
        }
    }

    let entered = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(RecordingHeldModel {
        entered: entered.clone(),
        released: released.clone(),
        release: release.clone(),
        requests,
    });
    let mut builder = AgentBuilder::new(AgentConfig::default());
    builder.timeline_store(dim_agent_runtime::TimelineStoreBinding::new(memory()));
    defaults::mock_hosts_with_model(
        &mut builder,
        dim_agent_capabilities::history::HistoryRenderer::default(),
        model,
    );
    defaults::install(&mut builder);
    let host = MinimalHost::start(&builder).await.unwrap();
    let session = host
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();

    let entries = Arc::new(Mutex::new(Vec::new()));
    let block = Arc::new(AtomicBool::new(true));
    let checks = session.session_service::<SubmitChecks>().unwrap();
    checks
        .register(
            host.root(),
            "policy",
            Arc::new(ToggleCheck {
                entries: entries.clone(),
                block: block.clone(),
            }),
        )
        .unwrap();

    session
        .input(input("test:chk-drive", "drive turn"), "main")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("turn reaches model");
    let held = session
        .input(input("test:chk-held", "queued"), "main")
        .await
        .unwrap();
    let queue = session
        .line("main")
        .and_then(|owner| owner.service::<InputQueue>())
        .unwrap();

    let blocked = queue
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("blocked edit"),
            operation_id: Some("op-blocked".into()),
            expected_revision: Some(0),
        })
        .await;
    assert!(
        matches!(blocked, Err(AgentError::InputBlocked(ref msg)) if msg == "edit blocked by policy"),
        "expected InputBlocked, got {blocked:?}"
    );
    assert!(
        !branch_events(&session, "main", ..)
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(
                event.kind,
                EventKind::InputUpdate(_) | EventKind::InputUpdated(_)
            ))
    );

    block.store(false, Ordering::SeqCst);
    let fresh = queue
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("allowed edit"),
            operation_id: Some("op-allowed".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    assert!(matches!(
        fresh.update,
        InputUpdateStatus::Updated { revision: 1, .. }
    ));
    assert_eq!(
        fresh.warnings,
        vec![SubmitWarning {
            check: "policy".into(),
            message: "update warning".into(),
        }]
    );

    let replayed = queue
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("allowed edit"),
            operation_id: Some("op-allowed".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    assert!(matches!(
        replayed.update,
        InputUpdateStatus::Updated { revision: 1, .. }
    ));
    assert!(replayed.warnings.is_empty());

    let conflict = queue
        .update(InputUpdateData {
            input_id: held.id.clone(),
            user: user_text_input("stale edit"),
            operation_id: Some("op-stale".into()),
            expected_revision: Some(0),
        })
        .await
        .unwrap();
    assert!(matches!(
        conflict.update,
        InputUpdateStatus::Conflict { .. }
    ));
    assert!(conflict.warnings.is_empty());

    let not_held = queue
        .update(InputUpdateData {
            input_id: "missing".into(),
            user: user_text_input("missing edit"),
            operation_id: None,
            expected_revision: None,
        })
        .await
        .unwrap();
    assert!(matches!(not_held.update, InputUpdateStatus::NotHeld { .. }));
    assert!(not_held.warnings.is_empty());

    let updated_event = branch_events(&session, "main", ..)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match &event.kind {
            EventKind::InputUpdated(data) => Some(data.clone()),
            _ => None,
        })
        .expect("input/updated event");
    assert_eq!(updated_event.user.content.len(), 2);
    assert!(matches!(
        &updated_event.user.content[1],
        ContentBlock::Text { text } if text.contains("checked update")
    ));
    assert!(
        entries
            .lock()
            .unwrap()
            .iter()
            .all(|entry| *entry == SubmitEntry::Update)
    );

    released.store(true, Ordering::SeqCst);
    release.notify_waiters();
    session.idle("main").await.unwrap();
    host.close().await.unwrap();
}
