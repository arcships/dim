use super::*;
use dim_agent_runtime::{SessionConfig, StoredEvent, TimelineKey, TimelineStore};
use dim_app_server::storage::{SqliteStorage, SqliteTimelineStore};
use rusqlite::{Connection, OptionalExtension, params};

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
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 16_000).await;

    let server = tokio::spawn(launch_with(
        Arc::new(MockTools),
        ServerConfig {
            database_path: Some(database),
            startup_timeout: Duration::from_millis(600),
            ..Default::default()
        },
        |_| {},
    ));
    let (server, _agent) = tokio::time::timeout(Duration::from_secs(120), server)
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
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");

    let server = tokio::spawn(launch_with(
        Arc::new(MockTools),
        ServerConfig {
            database_path: Some(database),
            ..Default::default()
        },
        |_| {},
    ));
    let (server, _agent) = tokio::time::timeout(Duration::from_secs(120), server)
        .await
        .expect("the daemon did not finish starting in time")
        .unwrap();
    server.shutdown();
    server.join().await.unwrap();
}

use dim_agent_runtime::ExternalProgress;
use std::sync::atomic::{AtomicBool, Ordering};

static AFTER_COPY_ENTERED: AtomicBool = AtomicBool::new(false);
static AFTER_COPY_RELEASED: AtomicBool = AtomicBool::new(false);

fn stalls_after_copy(stage: &str) -> dim_agent_runtime::Result<()> {
    if stage == "after_copy" {
        AFTER_COPY_ENTERED.store(true, Ordering::Relaxed);
        while !AFTER_COPY_RELEASED.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_startup_migration_times_out_and_recovers() {
    AFTER_COPY_ENTERED.store(false, Ordering::Relaxed);
    AFTER_COPY_RELEASED.store(false, Ordering::Relaxed);
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store(&database, 2000).await;

    let baseline_events: i64 = Connection::open(&database)
        .unwrap()
        .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
        .unwrap();
    let started = std::time::Instant::now();
    let config = ServerConfig {
        database_path: Some(database.clone()),
        startup_timeout: Duration::from_millis(800),
        testing_migration_fault: Some(stalls_after_copy),
        ..Default::default()
    };
    let attempt = tokio::spawn(try_launch_with(Arc::new(MockTools), config, |_| {}));
    let entered = std::time::Instant::now();
    while !AFTER_COPY_ENTERED.load(Ordering::Relaxed) {
        assert!(
            entered.elapsed() < Duration::from_secs(30),
            "the migration must reach the copy boundary"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let outcome = tokio::time::timeout(Duration::from_secs(15), attempt)
        .await
        .expect("the stalled startup never finished failing")
        .unwrap();
    let elapsed = started.elapsed();
    let failure = match outcome {
        Ok(server) => {
            server.shutdown();
            server.join().await.unwrap();
            panic!("a stalled startup migration must fail");
        }
        Err(failure) => failure,
    };
    assert!(
        failure.to_string().contains("timed out"),
        "the startup failure must report the timeout: {failure}"
    );
    assert!(
        elapsed < Duration::from_secs(12),
        "the startup must fail fast once the watchdog fires instead of hanging on the migration thread: {elapsed:?}"
    );

    AFTER_COPY_RELEASED.store(true, Ordering::Relaxed);
    let migrated = std::time::Instant::now();
    loop {
        let format: Option<i64> =
            Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()
                .and_then(|connection| {
                    connection
                        .query_row("SELECT version FROM agent_store_format", [], |row| {
                            row.get(0)
                        })
                        .ok()
                });
        if format == Some(64) {
            break;
        }
        assert!(
            migrated.elapsed() < Duration::from_secs(20),
            "the abandoned migration never finished rewriting the store"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let retry_deadline = std::time::Instant::now() + Duration::from_secs(20);
    let server = loop {
        match try_launch_with(
            Arc::new(MockTools),
            ServerConfig {
                database_path: Some(database.clone()),
                ..Default::default()
            },
            |_| {},
        )
        .await
        {
            Ok(server) => break server,
            Err(failure) => {
                assert!(
                    std::time::Instant::now() < retry_deadline,
                    "the store never recovered after the abandoned migration: {failure}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert!(
        server.unix_path.as_ref().is_some_and(|path| path.exists()),
        "the recovered daemon must bind its socket"
    );
    let events: i64 =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
            .unwrap();
    assert_eq!(
        events, baseline_events,
        "the recovered store keeps the migrated rows"
    );
    server.shutdown();
    server.join().await.unwrap();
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
        while stop_rx.try_recv().is_err() {
            samples.push(probe.last());
            std::thread::sleep(Duration::from_millis(100));
        }
        samples
    });

    let path = database.clone();
    let path_for_assert = database.clone();
    dim_app_server::storage::migrate_store_prepare_with_fault(path, None, Some(external)).unwrap();
    let finished = tokio::time::Instant::now();
    stop_tx.send(()).unwrap();
    let samples = sampler.join().unwrap();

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
    drop(path_for_assert);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_store_with_a_fast_row_copy_still_outlives_a_small_startup_timeout() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("dimcode.sqlite");
    make_v61_store_with_delta(&database, 30, |_| "x".repeat(4 * 1024 * 1024)).await;

    let server = tokio::spawn(launch_with(
        Arc::new(MockTools),
        ServerConfig {
            database_path: Some(database),
            startup_timeout: Duration::from_secs(1),
            ..Default::default()
        },
        |_| {},
    ));
    let (server, _agent) = tokio::time::timeout(Duration::from_secs(120), server)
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
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stall {
            command.env("DIM_TEST_MIGRATION_STALL_AT", "after_copy");
        }
        command.spawn().expect("the daemon binary must spawn")
    };

    let started = std::time::Instant::now();
    let daemon = spawn(true);
    let (status, mut daemon) = tokio::task::spawn_blocking(move || {
        let mut daemon = daemon;
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                return (status, daemon);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the daemon never exited after its startup timed out"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(25),
        "the daemon must exit in bounded time once startup fails: {elapsed:?}"
    );
    assert!(
        !status.success(),
        "a startup that timed out must exit with a failure: {status}"
    );
    let mut stderr = String::new();
    daemon
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        stderr.contains("timed out"),
        "the daemon must report the startup timeout: {stderr}"
    );

    let mut daemon = spawn(false);
    let recovered = std::time::Instant::now();
    while !socket.exists() {
        if let Some(status) = daemon.try_wait().unwrap() {
            let mut output = String::new();
            daemon
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut output)
                .unwrap();
            panic!("the recovering daemon exited before binding its socket ({status}): {output}");
        }
        assert!(
            recovered.elapsed() < Duration::from_secs(25),
            "the daemon never recovered the store the timed-out startup abandoned"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let events: i64 =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT count(*) FROM timeline_events", [], |row| row.get(0))
            .unwrap();
    assert_eq!(
        events, baseline_events,
        "the recovered migration preserves the store rows"
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
}
