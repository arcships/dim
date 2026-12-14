use super::{
    ColdSnapshot, load_manifest,
    pack::{RawLogicalEvent, SessionInput, encode_session_pack, write_encoded_pack},
    read::ColdContentLookup,
};
use crate::storage::{
    binding, codec,
    compact::{blob32_to_hex, decode_hex32},
    migrate,
    sqlite::{self, error, store_bytes},
    timeline::{Row, read_sequence, sql_sequence},
};
use dim_agent_runtime::Result;
use dim_agent_types::ROOT_BRANCH_ID;
use rusqlite::{Connection, TransactionBehavior};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealOutcome {
    pub session_id: String,
    pub events_sealed: u64,
    pub content_sealed: u64,
    pub blobs_interned: u64,
    pub blocks_written: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedStore {
    pub sessions_sealed: u64,
    pub events_sealed: u64,
    pub before_bytes: u64,
    pub after_bytes: u64,
}

pub(super) fn load_session_input(
    connection: &Connection,
    session_id: &str,
) -> Result<SessionInput> {
    let mut branch_events: BTreeMap<String, Vec<RawLogicalEvent>> = BTreeMap::new();
    let mut content: BTreeMap<[u8; 32], (String, String)> = BTreeMap::new();
    let mut arrays: BTreeMap<[u8; 32], (u64, Vec<[u8; 32]>)> = BTreeMap::new();
    let mut snap_map: BTreeMap<(String, String, u64), ColdSnapshot> = BTreeMap::new();

    if let Some(existing) = load_manifest(connection, session_id)? {
        let mut lookup = ColdContentLookup::new(existing.clone());
        for loc in &existing.content_index {
            let hex = blob32_to_hex(&loc.hash)?;
            if let Some((kind, body)) = lookup.fetch_content(connection, session_id, &hex)? {
                content.insert(loc.hash, (kind, body));
            }
        }
        for arr in &existing.array_index {
            arrays.insert(arr.array_id, (arr.length, arr.refs.clone()));
        }
        for snap in existing.snapshots {
            snap_map.insert(
                (
                    snap.branch_id.clone(),
                    snap.interpreter.clone(),
                    snap.sequence,
                ),
                snap,
            );
        }
        for branch in &existing.branches {
            let events = lookup.decode_raw_branch_events(connection, session_id, branch)?;
            branch_events.insert(branch.branch_id.clone(), events);
        }
    }

    let mut branch_stmt = connection
        .prepare("SELECT branch_id FROM timeline_branches WHERE session_id = ?1 ORDER BY branch_id")
        .map_err(error)?;
    let branch_ids: Vec<String> = branch_stmt
        .query_map([session_id], |row| row.get(0))
        .map_err(error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(error)?;
    for branch_id in branch_ids {
        branch_events.entry(branch_id).or_default();
    }

    let mut ev_stmt = connection
        .prepare(
            "SELECT branch_id, kind, body, context_render, context_state \
             FROM timeline_events WHERE session_id = ?1 ORDER BY branch_id, sequence",
        )
        .map_err(error)?;
    let mut ev_rows = ev_stmt.query([session_id]).map_err(error)?;
    while let Some(row) = ev_rows.next().map_err(error)? {
        let branch_id: String = row.get(0).map_err(error)?;
        let kind: String = row.get(1).map_err(error)?;
        let body: String = row.get(2).map_err(error)?;
        let context_render = row.get::<_, i64>(3).map_err(error)? != 0;
        let context_state = row.get::<_, i64>(4).map_err(error)? != 0;
        let parsed: Row = serde_json::from_str(&body).map_err(error)?;
        let target = branch_events.entry(branch_id).or_default();
        match parsed {
            Row::Event { record } => {
                let seq = record.event["sequence"]
                    .as_u64()
                    .ok_or_else(|| error("event missing sequence during seal"))?;
                target.push(RawLogicalEvent {
                    seq,
                    batch_end: record.batch_end,
                    kind,
                    context_render,
                    context_state,
                    wire: *record,
                });
            }
            Row::Output {
                turn_id,
                request_id,
                records,
                ..
            } => {
                for mut wire in records {
                    let seq = wire.event["sequence"]
                        .as_u64()
                        .ok_or_else(|| error("output event missing sequence during seal"))?;
                    if let Some(data) = wire.event["data"].as_object_mut() {
                        data.insert("turn_id".into(), turn_id.clone().into());
                        data.insert("request_id".into(), request_id.clone().into());
                    }
                    target.push(RawLogicalEvent {
                        seq,
                        batch_end: wire.batch_end,
                        kind: kind.clone(),
                        context_render,
                        context_state,
                        wire,
                    });
                }
            }
        }
    }

    let mut ct_stmt = connection
        .prepare("SELECT hash, kind, body, encoding FROM timeline_content WHERE session_id = ?1")
        .map_err(error)?;
    let mut ct_rows = ct_stmt.query([session_id]).map_err(error)?;
    while let Some(row) = ct_rows.next().map_err(error)? {
        let hash_vec: Vec<u8> = row.get(0).map_err(error)?;
        let hash: [u8; 32] = hash_vec
            .try_into()
            .map_err(|_| error("content hash must be 32 bytes"))?;
        let kind: String = row.get(1).map_err(error)?;
        let encoding: i64 = row.get(3).map_err(error)?;
        let stored = codec::content_body(row, 2).map_err(error)?;
        let body = codec::decode_content(&stored, encoding)?;
        content.insert(hash, (kind, body));
    }

    let mut arr_stmt = connection
        .prepare(
            "SELECT array_id, element_index, content_ref, array_length \
             FROM timeline_array_elements WHERE session_id = ?1 ORDER BY array_id, element_index",
        )
        .map_err(error)?;
    let mut arr_rows = arr_stmt.query([session_id]).map_err(error)?;
    while let Some(row) = arr_rows.next().map_err(error)? {
        let aid_vec: Vec<u8> = row.get(0).map_err(error)?;
        let aid: [u8; 32] = aid_vec
            .try_into()
            .map_err(|_| error("array_id must be 32 bytes"))?;
        let cref_vec: Vec<u8> = row.get(2).map_err(error)?;
        let cref: [u8; 32] = cref_vec
            .try_into()
            .map_err(|_| error("content_ref must be 32 bytes"))?;
        let length: Option<i64> = row.get(3).map_err(error)?;
        let entry = arrays.entry(aid).or_insert_with(|| (0, Vec::new()));
        if let Some(len) = length {
            entry.0 = u64::try_from(len).map_err(error)?;
        }
        entry.1.push(cref);
    }

    let mut snap_stmt = connection
        .prepare(
            "SELECT branch_id, sequence, interpreter, uuid_id, event_id, state \
             FROM timeline_snapshots WHERE session_id = ?1 ORDER BY branch_id, sequence",
        )
        .map_err(error)?;
    let mut snap_rows = snap_stmt.query([session_id]).map_err(error)?;
    while let Some(row) = snap_rows.next().map_err(error)? {
        let snap = ColdSnapshot {
            branch_id: row.get(0).map_err(error)?,
            sequence: read_sequence(row, 1).map_err(error)?,
            interpreter: row.get(2).map_err(error)?,
            uuid_id: row.get(3).map_err(error)?,
            event_id: row.get(4).map_err(error)?,
            state: row.get(5).map_err(error)?,
        };
        snap_map.insert(
            (
                snap.branch_id.clone(),
                snap.interpreter.clone(),
                snap.sequence,
            ),
            snap,
        );
    }

    Ok(SessionInput {
        branch_events,
        content,
        arrays,
        snapshots: snap_map.into_values().collect(),
    })
}

pub fn seal_session(connection: &mut Connection, session_id: &str) -> Result<SealOutcome> {
    let input = load_session_input(connection, session_id)?;
    let encoded = encode_session_pack(input)?;
    let blocks_written = encoded.blocks.len() as u64;

    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(error)?;
    for table in [
        "timeline_output_ids",
        "timeline_member_roots",
        "timeline_member_origins",
        "timeline_member_terminals",
        "timeline_member_nodes",
        "timeline_text",
        "timeline_text_watermarks",
        "timeline_snapshots",
        "timeline_events",
        "timeline_content",
        "timeline_array_elements",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE session_id = ?1"),
            [session_id],
        )
        .map_err(error)?;
    }
    write_encoded_pack(&tx, session_id, &encoded)?;
    tx.commit().map_err(error)?;

    Ok(SealOutcome {
        session_id: session_id.to_owned(),
        events_sealed: encoded.events_sealed,
        content_sealed: encoded.content_sealed,
        blobs_interned: encoded.blobs_interned,
        blocks_written,
    })
}

pub fn seal_store(path: PathBuf, vacuum: bool) -> Result<SealedStore> {
    if !path.is_file() {
        return Err(error(format!("No dimcode database at {}", path.display())));
    }
    let path = path.canonicalize().map_err(error)?;
    let _lease = match sqlite::try_lock_database(&path)? {
        Ok(lease) => lease,
        Err(()) => {
            return Err(error(format!(
                "another process owns the SQLite database: {}",
                path.display()
            )));
        }
    };
    if migrate::has_pending_cutover(&path) {
        return Err(error(format!(
            "native store at {} has an interrupted offline migration cutover; run `dimcode daemon migrate` to complete recovery",
            path.display()
        )));
    }
    binding::needs_binding(&path, None)?;

    let before_bytes = store_bytes(&path);
    let mut connection = Connection::open(&path).map_err(error)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(error)?;
    sqlite::functions(&connection)?;
    if !sqlite::is_current_format(&connection)? {
        return Err(error(format!(
            "unsupported Timeline storage format at {}; migrate to v{} before sealing",
            path.display(),
            sqlite::FORMAT
        )));
    }

    let sessions: Vec<String> = connection
        .prepare(
            "SELECT DISTINCT session_id FROM timeline_events \
             UNION SELECT DISTINCT session_id FROM timeline_content \
             ORDER BY session_id",
        )
        .map_err(error)?
        .query_map([], |row| row.get(0))
        .map_err(error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(error)?;

    let mut sessions_sealed = 0u64;
    let mut events_sealed = 0u64;
    for session_id in sessions {
        let outcome = seal_session(&mut connection, &session_id)?;
        sessions_sealed += 1;
        events_sealed += outcome.events_sealed;
    }

    if vacuum {
        connection
            .execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .map_err(error)?;
    } else {
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(error)?;
    }
    connection.close().map_err(|(_, failure)| error(failure))?;

    let after_bytes = store_bytes(&path);
    Ok(SealedStore {
        sessions_sealed,
        events_sealed,
        before_bytes,
        after_bytes,
    })
}

pub(crate) fn write_forked_cold_prefix(
    tx: &Connection,
    source: &str,
    fork: &str,
    at: u64,
) -> Result<()> {
    let mut input = load_session_input(tx, source)?;
    let main_events: Vec<RawLogicalEvent> = input
        .branch_events
        .remove(ROOT_BRANCH_ID)
        .unwrap_or_default()
        .into_iter()
        .filter(|item| item.seq <= at)
        .map(|mut item| {
            item.batch_end = item.batch_end.min(at);
            item.wire.batch_end = item.wire.batch_end.min(at);
            item
        })
        .collect();

    let mut branch_events = BTreeMap::new();
    branch_events.insert(ROOT_BRANCH_ID.to_owned(), main_events);
    let snapshots = input
        .snapshots
        .into_iter()
        .filter(|snap| snap.branch_id == ROOT_BRANCH_ID && snap.sequence <= at)
        .collect();
    let mut fork_input = SessionInput {
        branch_events,
        content: input.content,
        arrays: input.arrays,
        snapshots,
    };

    let mut needed_content: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut needed_arrays: BTreeSet<[u8; 32]> = BTreeSet::new();
    if let Some(events) = fork_input.branch_events.get(ROOT_BRANCH_ID) {
        for item in events {
            for (_, hex) in item.wire.references() {
                if let Ok(h) = decode_hex32(hex) {
                    needed_content.insert(h);
                }
            }
            for arr in item.wire.array_references() {
                if let Ok(a) = decode_hex32(&arr.id) {
                    needed_arrays.insert(a);
                }
            }
        }
    }
    let mut stack: Vec<[u8; 32]> = needed_content.iter().copied().collect();
    for arr_id in &needed_arrays {
        if let Some((_, refs)) = fork_input.arrays.get(arr_id) {
            for h in refs {
                if needed_content.insert(*h) {
                    stack.push(*h);
                }
            }
        }
    }
    while let Some(hash) = stack.pop() {
        if let Some((kind, body)) = fork_input.content.get(&hash)
            && kind == "node"
            && let Ok(parsed) = serde_json::from_str::<Value>(body)
        {
            for field in ["parent", "response_output"] {
                if let Some(hex) = parsed.get(field).and_then(Value::as_str)
                    && let Ok(dep) = decode_hex32(hex)
                    && needed_content.insert(dep)
                {
                    stack.push(dep);
                }
            }
        }
    }
    fork_input
        .content
        .retain(|hash, _| needed_content.contains(hash));
    fork_input
        .arrays
        .retain(|arr_id, _| needed_arrays.contains(arr_id));
    let encoded = encode_session_pack(fork_input)?;
    write_encoded_pack(tx, fork, &encoded)?;
    let _ = sql_sequence(at)?;
    Ok(())
}
