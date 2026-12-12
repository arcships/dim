use super::content_compression::{call, prepare, request};
use super::*;
use dim_agent_runtime::testing::store_records;

#[tokio::test]
async fn daemon_migrate_upgrades_a_v62_store_in_place() {
    let database = Database::new();
    let db = SqliteStorage::open(database.0.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    store
        .create_session("migrate", &SessionConfig::default())
        .await
        .unwrap();
    let request = request(
        vec![
            Message::text(Role::User, "migrate me"),
            Message::text(Role::Assistant, "migrated"),
        ],
        false,
    );
    append(
        &store,
        key("migrate", "main"),
        vec![prepare(1, request.clone()), call(2, request)],
    )
    .await
    .unwrap();
    let expected = store_records(store.as_ref(), &key("migrate", "main"), 1..=2)
        .await
        .unwrap();
    store.close().await.unwrap();
    db.close().await.unwrap();

    let before = {
        let connection = Connection::open(&database.0).unwrap();
        content_encoding::without_content_encoding(&connection);
        connection
            .execute_batch(
                "DROP INDEX IF EXISTS timeline_member_nodes_by_session;
                 DROP TABLE agent_store_format;
                 CREATE TABLE agent_store_format (version INTEGER NOT NULL PRIMARY KEY CHECK (version = 62));
                 INSERT INTO agent_store_format VALUES (62);",
            )
            .unwrap();
        connection
            .prepare(
                "SELECT lower(hex(hash)) || '|' || kind || '|' || quote(body) \
                 FROM timeline_content WHERE session_id='migrate' ORDER BY hash",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert!(!before.is_empty());

    let migrated = dim_app_server::storage::migrate_store(database.0.clone()).unwrap();
    assert_eq!(migrated.from, 62);
    assert_eq!(migrated.to, STORE_FORMAT);
    assert!(
        migrated.backup.is_none(),
        "a format step that only adds columns upgrades in place without a backup; a step that rewrites stored rows takes the offline staged migration with a backup"
    );
    let connection = Connection::open(&database.0).unwrap();
    let after: Vec<String> = connection
        .prepare(
            "SELECT lower(hex(hash)) || '|' || kind || '|' || quote(body) \
             FROM timeline_content WHERE session_id='migrate' ORDER BY hash",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        after, before,
        "the in-place migration must not rewrite a row"
    );
    assert_eq!(schema(&connection), schema_of(STORE_FORMAT));
    assert_eq!(
        connection
            .query_row("SELECT version FROM agent_store_format", [], |row| row
                .get::<_, u32>(0))
            .unwrap(),
        STORE_FORMAT
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM timeline_content WHERE encoding != 0 OR refs IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
    drop(connection);

    let db = SqliteStorage::open(database.0.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    let reread = store_records(store.as_ref(), &key("migrate", "main"), 1..=2)
        .await
        .unwrap();
    assert_eq!(reread.len(), expected.len());
    for (actual, expected) in reread.iter().zip(&expected) {
        assert_eq!(actual.event, expected.event);
        assert_eq!(
            serde_json::to_value(&actual.trace).unwrap(),
            serde_json::to_value(&expected.trace).unwrap()
        );
    }
    store.close().await.unwrap();
    db.close().await.unwrap();

    let again = dim_app_server::storage::migrate_store(database.0.clone()).unwrap();
    assert_eq!(again.from, STORE_FORMAT);
    assert_eq!(again.to, STORE_FORMAT);
    assert!(again.backup.is_none());
}

#[tokio::test]
async fn compressed_legacy_timelines_export_before_and_after_upgrade() {
    check_compressed_legacy_timeline(63).await;
    check_compressed_legacy_timeline(64).await;
    check_compressed_legacy_timeline(65).await;
}

async fn check_compressed_legacy_timeline(version: u32) {
    let database = Database::new();
    let db = SqliteStorage::open(database.0.clone()).unwrap();
    let store = SqliteTimelineStore::new(db.clone());
    store
        .create_session("compressed", &SessionConfig::default())
        .await
        .unwrap();
    let body = format!("v{version} compressed content ").repeat(400);
    let request = request(vec![Message::text(Role::User, body.clone())], true);
    append(
        &store,
        key("compressed", "main"),
        vec![prepare(1, request.clone()), call(2, request)],
    )
    .await
    .unwrap();
    store.close().await.unwrap();
    db.close().await.unwrap();
    {
        let connection = Connection::open(&database.0).unwrap();
        assert!(
            connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM timeline_content WHERE encoding != 0)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap(),
            "the old database must contain a compressed row"
        );
        if version == 63 {
            connection
                .execute_batch("DROP INDEX timeline_member_nodes_by_session")
                .unwrap();
        }
        connection
            .execute_batch(&format!(
                "DROP TABLE agent_store_format;
                 CREATE TABLE agent_store_format (version INTEGER NOT NULL PRIMARY KEY CHECK (version = {version}));
                 INSERT INTO agent_store_format VALUES ({version});"
            ))
            .unwrap();
    }
    let mut exported = Vec::new();
    dim_app_server::storage::export_timeline(database.0.clone(), "compressed", &mut exported)
        .await
        .unwrap();
    assert!(String::from_utf8(exported).unwrap().contains(&body));
    assert_eq!(
        SqliteStorage::open_read_only(database.0.clone()).unwrap().1,
        version
    );
    let backup = Database::new();
    std::fs::copy(&database.0, &backup.0).unwrap();
    let migrated = dim_app_server::storage::migrate_store(database.0.clone()).unwrap();
    assert_eq!(migrated.from, version);
    assert_eq!(migrated.to, STORE_FORMAT);
    let mut exported = Vec::new();
    dim_app_server::storage::export_timeline(database.0.clone(), "compressed", &mut exported)
        .await
        .unwrap();
    assert!(String::from_utf8(exported).unwrap().contains(&body));
    assert_eq!(
        SqliteStorage::open_read_only(backup.0.clone()).unwrap().1,
        version
    );
    let mut restored = Vec::new();
    dim_app_server::storage::export_timeline(backup.0.clone(), "compressed", &mut restored)
        .await
        .unwrap();
    assert!(String::from_utf8(restored).unwrap().contains(&body));
}
