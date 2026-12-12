use super::launch_server::{socket_dir_in, try_launch_server_with};
use super::*;
use dim_agent_runtime::{ExternalProgress, SessionConfig, StoredEvent, TimelineKey, TimelineStore};
use dim_app_server::storage::{SqliteStorage, SqliteTimelineStore};
use rusqlite::{Connection, OptionalExtension, params};

async fn try_launch_server(
    socket_dir: std::path::PathBuf,
    config: ServerConfig,
) -> dim_app_server::Result<RunningServer> {
    try_launch_server_with(socket_dir, config, |_| {}).await
}

async fn append(
    store: &SqliteTimelineStore,
    key: TimelineKey,
    records: Vec<StoredEvent>,
) -> dim_agent_runtime::Result<()> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    store.append(
        key,
        records,
        Box::new(move |result| {
            let _ = sender.send(result);
        }),
    )?;
    tokio::time::timeout(Duration::from_secs(180), receiver)
        .await
        .expect("the writer did not publish the write")
        .unwrap()
}

fn text(sequence: u64, delta: &str) -> StoredEvent {
    StoredEvent {
        event: Arc::new(dim_agent_types::AgentEvent {
            id: format!("event-{sequence}"),
            sequence,
            create_at: 1000 + sequence,
            tags: Some(vec!["stored".into()]),
            parent_call_id: None,
            kind: dim_agent_types::EventKind::Text(dim_agent_types::DeltaData {
                turn_id: "turn".into(),
                request_id: "request".into(),
                delta: delta.into(),
            }),
        }),
        trace: None,
        batch_end: sequence,
    }
}

fn decode_compact_id(uuid_id: i64, bytes: &[u8]) -> String {
    if uuid_id == 1 {
        uuid::Uuid::from_bytes(bytes.try_into().unwrap())
            .as_hyphenated()
            .to_string()
    } else {
        String::from_utf8(bytes.to_vec()).unwrap()
    }
}

async fn make_v61_store(path: &std::path::Path, events: u64) {
    make_v61_store_with_delta(path, events, |sequence| format!("delta {sequence}")).await
}

async fn make_v61_store_with_delta(
    path: &std::path::Path,
    events: u64,
    delta: impl Fn(u64) -> String,
) {
    let db = SqliteStorage::open(path.to_path_buf()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    store
        .create_session("migrate", &SessionConfig::default())
        .await
        .unwrap();
    let batch: Vec<_> = (1..=events)
        .map(|sequence| text(sequence, &delta(sequence)))
        .collect();
    append(
        &store,
        TimelineKey {
            session_id: "migrate".into(),
            branch_id: "main".into(),
        },
        batch,
    )
    .await
    .unwrap();
    store.close().await.unwrap();
    db.close().await.unwrap();

    let connection = Connection::open(path).unwrap();
    downgrade_v62_to_v61(&connection);
    drop(connection);
}

fn downgrade_v62_to_v61(connection: &Connection) {
    type EventRow = (
        String,
        String,
        i64,
        i64,
        String,
        String,
        i64,
        Option<Vec<u8>>,
        i64,
        i64,
    );
    type SnapshotRow = (String, String, i64, String, i64, Vec<u8>, String);
    let events: Vec<EventRow> = connection
        .prepare(
            "SELECT session_id, branch_id, sequence, last_sequence, kind, body, uuid_id, event_id, context_render, context_state \
             FROM timeline_events",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let snapshots: Vec<SnapshotRow> = connection
        .prepare(
            "SELECT session_id, branch_id, sequence, interpreter, uuid_id, event_id, state \
             FROM timeline_snapshots",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let output_ids: Vec<(String, i64, Vec<u8>, String, i64, i64)> = connection
        .prepare(
            "SELECT session_id, uuid_id, event_id, branch_id, physical_sequence, logical_sequence \
             FROM timeline_output_ids",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let has_encoding = connection
        .query_row(
            "SELECT 1 FROM pragma_table_info('timeline_content') WHERE name='encoding'",
            [],
            |_| Ok(()),
        )
        .optional()
        .unwrap()
        .is_some();
    let content: Vec<(String, String, String, rusqlite::types::Value, i64)> =
        if has_encoding {
            connection
            .prepare(
                "SELECT session_id, lower(hex(hash)), kind, body, encoding FROM timeline_content",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        } else {
            connection
                .prepare("SELECT session_id, lower(hex(hash)), kind, body FROM timeline_content")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, 0))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
    let array_elements: Vec<(String, String, i64, String, Option<i64>)> = connection
        .prepare(
            "SELECT session_id, lower(hex(array_id)), element_index, lower(hex(content_ref)), array_length \
             FROM timeline_array_elements",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();

    connection
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
             DROP INDEX IF EXISTS timeline_history_anchors;
             DROP INDEX IF EXISTS timeline_events_by_kind;
             DROP INDEX IF EXISTS timeline_policy_turns;
             DROP TRIGGER IF EXISTS timeline_text_delete;
             DROP TABLE IF EXISTS timeline_text;
             DROP TABLE IF EXISTS timeline_text_fts;
             DROP TABLE IF EXISTS timeline_text_watermarks;
             DROP TABLE IF EXISTS timeline_output_ids;
             DROP TABLE IF EXISTS timeline_array_elements;
             DROP TABLE IF EXISTS timeline_content;
             DROP TABLE IF EXISTS timeline_snapshots;
             DROP TABLE IF EXISTS timeline_events;",
        )
        .unwrap();

    let v61_stmts = [
        "CREATE TABLE timeline_content (session_id TEXT NOT NULL, hash TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (session_id, hash), FOREIGN KEY (session_id) REFERENCES agent_sessions(session_id))",
        "CREATE TABLE timeline_events (session_id TEXT NOT NULL, branch_id TEXT NOT NULL, sequence INTEGER NOT NULL CHECK (sequence > 0), last_sequence INTEGER NOT NULL CHECK (last_sequence >= sequence), kind TEXT NOT NULL, body TEXT NOT NULL, event_id TEXT, context_render INTEGER NOT NULL DEFAULT 0, context_state INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (session_id, branch_id, sequence), FOREIGN KEY (session_id, branch_id) REFERENCES timeline_branches(session_id, branch_id))",
        "CREATE TABLE timeline_snapshots (session_id TEXT NOT NULL, branch_id TEXT NOT NULL, sequence INTEGER NOT NULL CHECK (sequence > 0), interpreter TEXT NOT NULL, event_id TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY (session_id, branch_id, interpreter, sequence), FOREIGN KEY (session_id, branch_id, sequence) REFERENCES timeline_events(session_id, branch_id, sequence))",
        "CREATE INDEX timeline_events_by_id ON timeline_events(session_id, event_id) WHERE event_id IS NOT NULL",
        "CREATE INDEX timeline_events_branch_interrupts ON timeline_events(session_id, branch_id, sequence) WHERE kind = 'stop/interrupt' AND json_extract(body, '$.record.event.data.scope') = 'branch'",
        "CREATE INDEX timeline_events_requests ON timeline_events(session_id, branch_id, kind, coalesce(json_extract(body,'$.record.event.data.request_id'),json_extract(body,'$.request_id')), sequence) WHERE coalesce(json_extract(body,'$.record.event.data.request_id'),json_extract(body,'$.request_id')) IS NOT NULL",
        "CREATE INDEX timeline_events_inputs ON timeline_events(session_id, branch_id, kind, json_extract(body,'$.record.event.data.input_id'), sequence) WHERE json_extract(body,'$.record.event.data.input_id') IS NOT NULL",
        "CREATE INDEX timeline_events_users ON timeline_events(session_id, branch_id, kind, json_type(body,'$.record.event.data.user'), sequence) WHERE json_type(body,'$.record.event.data.user') IS NOT NULL",
        "CREATE INDEX timeline_input_submissions ON timeline_events(session_id, branch_id, json_extract(body, '$.record.event.data.submission_id'), sequence) WHERE kind = 'input/message'",
        "CREATE INDEX timeline_events_turns ON timeline_events(session_id,branch_id,kind,coalesce(json_extract(body,'$.record.event.data.turn_id'),json_extract(body,'$.turn_id')),sequence) WHERE coalesce(json_extract(body,'$.record.event.data.turn_id'),json_extract(body,'$.turn_id')) IS NOT NULL",
        "CREATE INDEX timeline_events_scopes ON timeline_events(session_id,branch_id,kind,json_extract(body,'$.record.event.data.scope.kind'),json_extract(body,'$.record.event.data.scope.timeline'),json_extract(body,'$.record.event.data.scope.id'),json_extract(body,'$.record.event.data.status'),sequence) WHERE kind='context/scope'",
        "CREATE INDEX timeline_events_source_positions ON timeline_events(session_id,branch_id,kind,json_extract(body,'$.record.event.data.epoch'),json_extract(body,'$.record.event.data.current.at.branch'),json_extract(body,'$.record.event.data.current.at.sequence'),sequence) WHERE kind='context-usage/recovered'",
        "CREATE INDEX timeline_events_context ON timeline_events(session_id, branch_id, sequence) WHERE context_render = 1 OR context_state = 1",
        "CREATE TABLE timeline_array_elements (session_id TEXT NOT NULL, array_id TEXT NOT NULL, element_index INTEGER NOT NULL CHECK(element_index >= 0), content_ref TEXT NOT NULL, array_length INTEGER, PRIMARY KEY(session_id, array_id, element_index), CHECK((element_index = 0 AND array_length IS NOT NULL AND array_length > 0) OR (element_index > 0 AND array_length IS NULL)))",
        "CREATE TABLE timeline_output_ids (session_id TEXT NOT NULL,event_id TEXT NOT NULL,branch_id TEXT NOT NULL,physical_sequence INTEGER NOT NULL CHECK(physical_sequence > 0),logical_sequence INTEGER NOT NULL CHECK(logical_sequence >= physical_sequence),PRIMARY KEY(session_id,event_id))",
        "CREATE INDEX timeline_output_ids_by_position ON timeline_output_ids(session_id,branch_id,physical_sequence,logical_sequence,event_id)",
        "CREATE TABLE timeline_text (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, branch_id TEXT NOT NULL, sequence INTEGER NOT NULL, physical_sequence INTEGER NOT NULL, property TEXT NOT NULL, partition_key TEXT NOT NULL, UNIQUE(session_id, branch_id, sequence, property))",
        "CREATE INDEX timeline_text_partition ON timeline_text(session_id, branch_id, property, partition_key, sequence)",
        "CREATE VIRTUAL TABLE timeline_text_fts USING fts5(text, content='', contentless_delete=1, detail=none, tokenize='trigram case_sensitive 1')",
        "CREATE TRIGGER timeline_text_delete AFTER DELETE ON timeline_text BEGIN DELETE FROM timeline_text_fts WHERE rowid=old.id; END",
        "CREATE TABLE timeline_text_tails (session_id TEXT NOT NULL, branch_id TEXT NOT NULL, request_id TEXT NOT NULL, tail TEXT NOT NULL, PRIMARY KEY(session_id, branch_id, request_id))",
    ];
    for sql in v61_stmts {
        connection.execute_batch(sql).unwrap();
    }
    for (session, hash, kind, body, encoding) in content {
        let body = crate::content_encoding::stored_content_text(body, encoding);
        connection
            .execute(
                "INSERT INTO timeline_content(session_id, hash, kind, body) VALUES (?1, ?2, ?3, ?4)",
                params![session, hash, kind, body],
            )
            .unwrap();
    }
    for (session, branch, seq, last, kind, body, uuid_id, event_id, render, state) in events {
        let id = event_id.map(|bytes| decode_compact_id(uuid_id, &bytes));
        connection
            .execute(
                "INSERT INTO timeline_events VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![session, branch, seq, last, kind, body, id, render, state],
            )
            .unwrap();
    }
    for (session, branch, seq, interpreter, uuid_id, event_id, state) in snapshots {
        let id = decode_compact_id(uuid_id, &event_id);
        connection
            .execute(
                "INSERT INTO timeline_snapshots VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![session, branch, seq, interpreter, id, state],
            )
            .unwrap();
    }
    for (session, uuid_id, event_id, branch, physical, logical) in output_ids {
        let id = decode_compact_id(uuid_id, &event_id);
        connection
            .execute(
                "INSERT INTO timeline_output_ids VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session, id, branch, physical, logical],
            )
            .unwrap();
    }
    for (session, array_id, element_index, content_ref, array_length) in array_elements {
        connection
            .execute(
                "INSERT INTO timeline_array_elements VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session, array_id, element_index, content_ref, array_length],
            )
            .unwrap();
    }
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS timeline_member_nodes_by_session;
             DROP TABLE agent_store_format;
             CREATE TABLE agent_store_format (version INTEGER NOT NULL PRIMARY KEY CHECK (version = 61));
             INSERT INTO agent_store_format VALUES (61);
             PRAGMA foreign_keys=ON;",
        )
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migrating_store_with_progress_outlives_a_small_startup_timeout() {
    let socket_dir = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 16_000).await;

    let config = ServerConfig {
        database_path: Some(database),
        startup_timeout: Duration::from_millis(600),
        ..ServerConfig::default()
    };
    let server = tokio::time::timeout(
        Duration::from_secs(120),
        try_launch_server(socket_dir_in(socket_dir.path()), config),
    )
    .await
    .expect("the daemon did not finish starting in time")
    .unwrap();
    assert!(
        server.unix_path.as_ref().is_some_and(|path| path.exists()),
        "the daemon must bind its socket after the migration"
    );
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_that_needs_no_migration_starts_within_the_same_budget() {
    let socket_dir = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    let existing = SqliteStorage::open(database.clone()).unwrap();
    existing.close().await.unwrap();
    assert_eq!(stored_format(&database), Some(64));

    let config = ServerConfig {
        database_path: Some(database.clone()),
        startup_timeout: Duration::from_secs(5),
        ..ServerConfig::default()
    };
    let started = std::time::Instant::now();
    let server = tokio::time::timeout(
        Duration::from_secs(30),
        try_launch_server(socket_dir_in(socket_dir.path()), config),
    )
    .await
    .expect("the daemon did not finish starting in time")
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "opening an existing v64 store must stay well inside the startup timeout: {:?}",
        started.elapsed()
    );
    assert!(
        server.unix_path.as_ref().is_some_and(|path| path.exists()),
        "the daemon must bind its socket"
    );
    server.shutdown();
    server.join().await.unwrap();
    assert_eq!(stored_format(&database), Some(64));
}

struct StallGate {
    entered: std::sync::Mutex<bool>,
    release: std::sync::Condvar,
}

impl StallGate {
    fn new() -> Self {
        Self {
            entered: std::sync::Mutex::new(false),
            release: std::sync::Condvar::new(),
        }
    }

    fn reset(&self) {
        *self.entered.lock().unwrap() = false;
    }

    fn entered(&self) -> bool {
        *self.entered.lock().unwrap()
    }

    fn block(&self, hold: Duration) {
        let deadline = std::time::Instant::now() + hold;
        let mut entered = self.entered.lock().unwrap();
        *entered = true;
        self.release.notify_all();
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self.release.wait_timeout(entered, remaining).unwrap();
            entered = next;
        }
    }
}

fn after_copy_gate() -> &'static StallGate {
    static GATE: std::sync::OnceLock<StallGate> = std::sync::OnceLock::new();
    GATE.get_or_init(StallGate::new)
}

fn stalls_after_copy(stage: &str) -> dim_agent_runtime::Result<()> {
    if stage == "after_copy" {
        after_copy_gate().block(Duration::from_millis(1500));
    }
    Ok(())
}

fn stalls_before_quick_check(stage: &str) -> dim_agent_runtime::Result<()> {
    if stage == "before_quick_check" {
        quick_check_gate().block(Duration::from_millis(2500));
    }
    Ok(())
}

fn quick_check_gate() -> &'static StallGate {
    static GATE: std::sync::OnceLock<StallGate> = std::sync::OnceLock::new();
    GATE.get_or_init(StallGate::new)
}

struct KillOnDrop(std::process::Child);

impl KillOnDrop {
    fn spawn(mut command: std::process::Command) -> (Self, std::process::ChildStderr) {
        let mut child = command.spawn().expect("the daemon binary must spawn");
        let stderr = child.stderr.take().expect("stderr must be piped");
        (Self(child), stderr)
    }
}

impl std::ops::Deref for KillOnDrop {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_startup_migration_times_out_and_recovers() {
    let socket_dir = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    after_copy_gate().reset();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 64).await;
    assert_eq!(stored_format(&database), Some(61));
    let baseline_events: i64 =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
            .unwrap();

    let config = ServerConfig {
        database_path: Some(database.clone()),
        output_root: Some(directory.path().join("output")),
        startup_timeout: Duration::from_millis(500),
        testing_migration_fault: Some(stalls_after_copy),
        ..ServerConfig::default()
    };
    let started = std::time::Instant::now();
    let failure = match tokio::time::timeout(
        Duration::from_secs(15),
        try_launch_server(socket_dir_in(socket_dir.path()), config),
    )
    .await
    .expect("a stalled startup migration must fail within the outer timeout")
    {
        Ok(server) => {
            server.shutdown();
            server.join().await.unwrap();
            panic!("a startup migration that stops making progress must time out");
        }
        Err(failure) => failure,
    };
    assert!(
        failure.to_string().contains("timed out"),
        "the watchdog must cancel the stalled migration: {failure}"
    );
    assert!(
        after_copy_gate().entered(),
        "the migration must reach the after_copy fault point before the watchdog fires"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "the cooperative cancellation must unwind before the 10s cancellation join budget: {:?}",
        started.elapsed()
    );
    assert_eq!(
        stored_format(&database),
        Some(61),
        "the cancelled migration must not have cut over to v64"
    );
    let staging = std::path::PathBuf::from(format!("{}.migrate-staging", database.display()));
    assert!(
        !staging.exists(),
        "the cancelled migration must clean its staging database before releasing the lease"
    );

    let restart = ServerConfig {
        database_path: Some(database.clone()),
        output_root: Some(directory.path().join("output")),
        ..ServerConfig::default()
    };
    let server = tokio::time::timeout(
        Duration::from_secs(30),
        try_launch_server(socket_dir_in(socket_dir.path()), restart),
    )
    .await
    .expect("the recovered daemon did not start in time")
    .expect("the store must reopen immediately once the cancelled migration has unwound");
    assert!(
        server.unix_path.as_ref().is_some_and(|path| path.exists()),
        "the recovered daemon must bind its socket"
    );
    server.shutdown();
    server.join().await.unwrap();
    assert_eq!(
        stored_format(&database),
        Some(64),
        "the restarted migration must finish upgrading the store"
    );
    let events: i64 =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
            .unwrap();
    assert_eq!(
        events, baseline_events,
        "the recovered store must preserve every event after cooperative cancellation"
    );
}

fn stored_format(database: &std::path::Path) -> Option<i64> {
    Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()
        .and_then(|connection| {
            connection
                .query_row("SELECT version FROM agent_store_format", [], |row| {
                    row.get(0)
                })
                .ok()
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_progressing_migration_reports_until_it_finishes() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 6000).await;

    let external = ExternalProgress::testing();
    let probe = external.clone();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let sampler = std::thread::spawn(move || {
        let mut samples: Vec<Option<tokio::time::Instant>> = Vec::new();
        loop {
            samples.push(probe.last());
            match stop_rx.recv_timeout(Duration::from_millis(100)) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        samples
    });
    struct SamplerJoin(
        std::sync::mpsc::Sender<()>,
        Option<std::thread::JoinHandle<Vec<Option<tokio::time::Instant>>>>,
    );
    impl SamplerJoin {
        fn finish(mut self) -> Vec<Option<tokio::time::Instant>> {
            let _ = self.0.send(());
            self.1.take().unwrap().join().unwrap()
        }
    }
    impl Drop for SamplerJoin {
        fn drop(&mut self) {
            let _ = self.0.send(());
            if let Some(sampler) = self.1.take() {
                let _ = sampler.join();
            }
        }
    }
    let sampler = SamplerJoin(stop_tx, Some(sampler));

    dim_app_server::storage::migrate_store_prepare_with_fault(
        database.clone(),
        None,
        Some(external),
    )
    .unwrap();
    let finished = tokio::time::Instant::now();
    let samples = sampler.finish();

    let distinct: Vec<tokio::time::Instant> = samples
        .iter()
        .flatten()
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert!(
        distinct.len() > 1,
        "a progressing migration must keep reporting new progress to the startup watchdog"
    );
    let mut worst_gap = Duration::ZERO;
    let mut last: Option<tokio::time::Instant> = None;
    for sample in &distinct {
        if let Some(before) = last {
            worst_gap = worst_gap.max(sample.duration_since(before));
        }
        last = Some(*sample);
    }
    assert!(
        worst_gap < Duration::from_millis(1500),
        "no migration phase may stay silent past the watchdog window; worst gap {worst_gap:?}"
    );
    let final_report = last.expect("the migration reported progress");
    assert!(
        finished.duration_since(final_report) < Duration::from_millis(1500),
        "the last migration phases must still renew the watchdog; finished {finished:?} last report {final_report:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_store_with_a_fast_row_copy_still_outlives_a_small_startup_timeout() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store_with_delta(&database, 30, |_| "x".repeat(4 * 1024 * 1024)).await;

    let socket_dir = tempfile::tempdir().unwrap();
    let config = ServerConfig {
        database_path: Some(database),
        startup_timeout: Duration::from_secs(1),
        ..ServerConfig::default()
    };
    let server = tokio::time::timeout(
        Duration::from_secs(120),
        try_launch_server(socket_dir_in(socket_dir.path()), config),
    )
    .await
    .expect("the daemon did not finish starting in time")
    .unwrap();
    assert!(
        server.unix_path.as_ref().is_some_and(|path| path.exists()),
        "the daemon must bind its socket after a migration dominated by its verify and copy phases"
    );
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_covers_the_post_commit_verification_of_the_installed_store() {
    let socket_dir = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    quick_check_gate().reset();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 64).await;

    let config = ServerConfig {
        database_path: Some(database),
        output_root: Some(directory.path().join("output")),
        startup_timeout: Duration::from_millis(800),
        testing_migration_fault: Some(stalls_before_quick_check),
        ..ServerConfig::default()
    };
    let server = tokio::time::timeout(
        Duration::from_secs(60),
        try_launch_server(socket_dir_in(socket_dir.path()), config),
    )
    .await
    .expect("the daemon did not finish starting in time")
    .unwrap();
    assert!(
        quick_check_gate().entered(),
        "the migration must reach the quick check on the installed database"
    );
    assert!(
        server.unix_path.as_ref().is_some_and(|path| path.exists()),
        "a stall inside the leased quick check must not trip the watchdog"
    );
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_exits_within_a_bounded_time_when_startup_times_out() {
    use std::io::Read;
    use std::process::Stdio;

    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let database = home.join("dimcode.sqlite");
    make_v61_store(&database, 2000).await;
    let baseline_events: i64 = Connection::open(&database)
        .unwrap()
        .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
        .unwrap();
    let socket_dir = directory.path().join("socket");
    std::fs::create_dir(&socket_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let socket = socket_dir.join("daemon.sock");

    let spawn = |stall: bool| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_dim-app-server"));
        command
            .arg("--mock-model")
            .arg("--home")
            .arg(&home)
            .arg("--unix")
            .arg(&socket)
            .arg("--no-ws")
            .env("DIM_TEST_APP_SERVER_STARTUP_TIMEOUT_MS", "800")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if stall {
            command.env("DIM_TEST_MIGRATION_STALL_AT", "after_copy");
        }
        KillOnDrop::spawn(command)
    };

    let started = std::time::Instant::now();
    let (mut daemon, stderr) = spawn(true);
    let draining = std::thread::spawn(move || {
        let mut collected = String::new();
        let mut stderr = stderr;
        let _ = stderr.read_to_string(&mut collected);
        collected
    });
    let (status, daemon) = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                return (Some(status), daemon);
            }
            if std::time::Instant::now() >= deadline {
                return (None, daemon);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    drop(daemon);
    let stderr = draining.join().expect("the stderr drain thread panicked");
    let elapsed = started.elapsed();
    let status = status.unwrap_or_else(|| {
        panic!("the daemon never exited after its startup timed out; stderr:\n{stderr}");
    });
    assert!(
        elapsed < Duration::from_secs(25),
        "the daemon must exit in bounded time once startup fails: {elapsed:?}"
    );
    assert!(
        !status.success(),
        "a startup that timed out must exit with a failure: {status}"
    );
    assert!(
        stderr.contains("dim-test-migration-stall: reached after_copy"),
        "the stalled daemon must reach the after_copy migration fault point: {stderr}"
    );
    assert!(
        stderr.contains("timed out"),
        "the daemon must report the startup watchdog firing: {stderr}"
    );
    assert!(
        stderr.contains("cancellation budget"),
        "a parked migration thread must trigger the bounded cancellation join error: {stderr}"
    );
    assert_eq!(
        stored_format(&database),
        Some(61),
        "the timed-out daemon must not have upgraded the store before exiting"
    );

    let (mut daemon, mut stderr_pipe) = spawn(false);
    let recovered = std::time::Instant::now();
    while !socket.exists() {
        if let Some(status) = daemon.try_wait().unwrap() {
            let mut output = String::new();
            stderr_pipe.read_to_string(&mut output).unwrap();
            panic!("the recovering daemon exited before binding its socket ({status}): {output}");
        }
        assert!(
            recovered.elapsed() < Duration::from_secs(25),
            "the daemon never recovered the store the timed-out startup abandoned"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(daemon);
    let events: i64 =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
            .unwrap();
    assert_eq!(
        events, baseline_events,
        "the recovered store keeps the migrated rows"
    );
    assert_eq!(
        stored_format(&database),
        Some(64),
        "the recovered store must finish the upgrade"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_v64_store_does_not_receive_a_migration_lease() {
    let socket_dir = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    let existing = SqliteStorage::open(database.clone()).unwrap();
    existing.close().await.unwrap();
    {
        let connection = Connection::open(&database).unwrap();
        connection
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
    }
    assert_eq!(stored_format(&database), Some(64));

    let reader =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader
        .execute_batch("BEGIN; SELECT version FROM agent_store_format;")
        .unwrap();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_millis(1500), release_rx).await;
        drop(reader);
    });

    let config = ServerConfig {
        database_path: Some(database.clone()),
        output_root: Some(directory.path().join("output")),
        startup_timeout: Duration::from_millis(500),
        ..ServerConfig::default()
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(15),
        try_launch_server(socket_dir_in(socket_dir.path()), config),
    )
    .await
    .expect("an ordinary v64 startup stall must settle within the outer timeout");
    let _ = release_tx.send(());
    holder.await.unwrap();

    let failure = match outcome {
        Ok(server) => {
            server.shutdown();
            server.join().await.unwrap();
            panic!(
                "an ordinary v64 store stalled while switching to WAL must time out instead of receiving a migration lease"
            );
        }
        Err(failure) => failure,
    };
    assert!(
        failure.to_string().contains("timed out"),
        "an ordinary v64 store must fail with the startup timeout: {failure}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_with_a_preexisting_backup_wal_preserves_it_and_succeeds() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 32).await;

    let source_wal = std::path::PathBuf::from(format!("{}-wal", database.display()));
    {
        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO timeline_content(session_id, hash, kind, body) VALUES (?1, ?2, 'delta', ?3)",
                params!["migrate", format!("{:064x}", 0xffff_1000u32), "v61-wal-frame"],
            )
            .unwrap();
        let db_bytes = std::fs::read(&database).unwrap();
        let wal_bytes = std::fs::read(&source_wal).expect("v61 source must carry an active WAL");
        assert!(!wal_bytes.is_empty(), "the v61 source WAL must hold frames");
        drop(connection);
        std::fs::write(&database, &db_bytes).unwrap();
        std::fs::write(&source_wal, &wal_bytes).unwrap();
    }
    assert!(
        source_wal.is_file(),
        "the v61 source WAL must remain on disk for the backup copy"
    );

    let preexisting_backup = std::path::PathBuf::from(format!("{}.v61.bak", database.display()));
    let preexisting_backup_wal =
        std::path::PathBuf::from(format!("{}.v61.bak-wal", database.display()));
    let sentinel = b"preexisting-backup-wal-bytes";
    std::fs::write(&preexisting_backup_wal, sentinel).unwrap();
    assert!(
        !preexisting_backup.exists(),
        "the default main backup path must be absent to trigger the sidecar collision"
    );

    dim_app_server::storage::migrate_store_prepare_with_fault(database.clone(), None, None)
        .expect("migration must avoid a pre-existing backup WAL sidecar and succeed");

    assert_eq!(
        stored_format(&database),
        Some(64),
        "the migration must finish upgrading to v64"
    );
    assert_eq!(
        std::fs::read(&preexisting_backup_wal).unwrap(),
        sentinel,
        "a pre-existing .bak-wal file must be preserved byte-for-byte"
    );
    assert!(
        !preexisting_backup.exists(),
        "the migration must not reuse the backup slot whose -wal sidecar already exists"
    );
    let backups: Vec<_> = std::fs::read_dir(directory.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("dimcode.sqlite.v61.") && name.ends_with(".bak"))
        .collect();
    assert_eq!(
        backups.len(),
        1,
        "the migration must create an alternate backup file when default -wal is occupied: {backups:?}"
    );
    assert!(
        directory
            .path()
            .join(format!("{}-wal", backups[0]))
            .is_file(),
        "the alternate backup must also copy the source WAL"
    );
    let wal_preserved: i64 =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM timeline_content WHERE body = 'v61-wal-frame'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(
        wal_preserved, 1,
        "frames committed in the v61 WAL must survive the migration"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cutover_failure_reports_the_actual_backup_path_from_the_journal() {
    fn fail_after_rename(stage: &str) -> dim_agent_runtime::Result<()> {
        if stage == "after_rename" {
            return Err(dim_agent_runtime::AgentError::Storage(
                "injected after_rename".into(),
            ));
        }
        Ok(())
    }

    fn fail_before_swap(stage: &str) -> dim_agent_runtime::Result<()> {
        if stage == "before_swap" {
            return Err(dim_agent_runtime::AgentError::Storage(
                "injected before_swap".into(),
            ));
        }
        Ok(())
    }

    let read_journal_backup = |database: &std::path::Path| -> std::path::PathBuf {
        let journal_path =
            std::path::PathBuf::from(format!("{}.migrate-commit", database.display()));
        let journal: Value = serde_json::from_slice(
            &std::fs::read(&journal_path)
                .expect("cutover failure must leave the cutover journal on disk"),
        )
        .expect("cutover journal must be valid json");
        std::path::PathBuf::from(
            journal
                .get("backup")
                .and_then(Value::as_str)
                .expect("cutover journal must record the backup path"),
        )
    };

    for occupy_with_dir in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("dimcode.sqlite");
        make_v61_store(&database, 32).await;
        let canonical = database.canonicalize().unwrap();
        let default_backup = std::path::PathBuf::from(format!("{}.v61.bak", canonical.display()));
        if occupy_with_dir {
            std::fs::create_dir(&default_backup).unwrap();
        } else {
            std::fs::write(&default_backup, b"older-backup").unwrap();
        }

        if !occupy_with_dir {
            assert!(
                dim_app_server::storage::migrate_store_prepare_with_fault(
                    database.clone(),
                    Some(fail_before_swap),
                    None,
                )
                .is_err(),
                "before_swap fault must fail before creating a cutover journal"
            );
            let pre_swap_note = std::fs::read_to_string(format!("{}.startup", canonical.display()))
                .expect("failed migration must write a startup failure note");
            assert!(
                pre_swap_note.contains(&format!(
                    "The store at {} was left exactly as it was.",
                    canonical.display()
                )),
                "failure before cutover must report the store untouched even when an older .bak exists: {pre_swap_note}"
            );
        }

        assert!(
            dim_app_server::storage::migrate_store_prepare_with_fault(
                database.clone(),
                Some(fail_after_rename),
                None,
            )
            .is_err(),
            "after_rename fault must fail after cutover journal creation"
        );
        let actual_backup = read_journal_backup(&canonical);
        assert_ne!(
            actual_backup, default_backup,
            "an occupied default backup slot must cause migration to pick a timestamped backup"
        );
        assert!(
            actual_backup.is_file(),
            "the actual backup recorded in PendingCutover must exist on disk"
        );

        let note = std::fs::read_to_string(format!("{}.startup", canonical.display()))
            .expect("failed cutover must write a startup failure note");
        assert!(
            note.contains(&format!(
                "The pre-migration copy is kept at {}.",
                actual_backup.display()
            )),
            "failure note must point to PendingCutover.backup ({}) instead of default slot: {note}",
            actual_backup.display()
        );
        assert!(
            !note.contains("was left exactly as it was"),
            "failure after rename must never claim the canonical store was left untouched: {note}"
        );

        assert!(
            dim_app_server::storage::migrate_store_prepare_with_fault(
                database.clone(),
                Some(fail_after_rename),
                None,
            )
            .is_err(),
            "retrying a pending cutover with after_rename fault must fail again"
        );
        let retry_note = std::fs::read_to_string(format!("{}.startup", canonical.display()))
            .expect("retried cutover failure must write a startup failure note");
        assert!(
            retry_note.contains(&format!(
                "The pre-migration copy is kept at {}.",
                actual_backup.display()
            )),
            "retrying a pending cutover must still report PendingCutover.backup: {retry_note}"
        );

        let recovered = SqliteStorage::open(database.clone())
            .expect("subsequent startup must recover from the pending cutover journal");
        recovered.close().await.unwrap();
        assert_eq!(stored_format(&canonical), Some(64));
        assert!(
            actual_backup.is_file(),
            "recovery must preserve the timestamped backup"
        );
        if !occupy_with_dir {
            assert_eq!(
                std::fs::read(&default_backup).unwrap(),
                b"older-backup",
                "the pre-existing default backup file must remain untouched"
            );
        }
    }
}
