use super::{
    BranchManifest, ColdContentBlock, ColdContentBody, ColdContentEntry, ColdEventBlock,
    ColdManifest, intern::BlobReader, load_block_payload, load_manifest, pack::RawLogicalEvent,
    zstd_decompress,
};
use crate::storage::{
    codec::{Reader, WireEvent},
    compact::{blob32_to_hex, decode_event_id, decode_hex32},
    sqlite::error,
    timeline::Rows,
};
use dim_agent_runtime::{AgentError, Result, StoredEvent, TimelineKey};
use dim_agent_types::RecoverySnapshot;
use rusqlite::Connection;
use std::{collections::HashMap, ops::RangeInclusive};

pub(crate) struct ColdContentLookup {
    manifest: ColdManifest,
    content_cache: HashMap<u32, Vec<ColdContentEntry>>,
}

impl ColdContentLookup {
    pub(super) fn new(manifest: ColdManifest) -> Self {
        Self {
            manifest,
            content_cache: HashMap::new(),
        }
    }

    pub(crate) fn fetch_content(
        &mut self,
        connection: &Connection,
        session: &str,
        reference: &str,
    ) -> Result<Option<(String, String)>> {
        let Ok(hash) = decode_hex32(reference) else {
            return Ok(None);
        };
        let Ok(idx) = self
            .manifest
            .content_index
            .binary_search_by_key(&hash, |loc| loc.hash)
        else {
            return Ok(None);
        };
        let loc = self.manifest.content_index[idx].clone();
        if let std::collections::hash_map::Entry::Vacant(slot) =
            self.content_cache.entry(loc.block_id)
        {
            let payload = load_block_payload(connection, session, loc.block_id)?;
            let raw = zstd_decompress(&payload)?;
            let block: ColdContentBlock = serde_json::from_slice(&raw).map_err(error)?;
            slot.insert(block.entries);
        }
        let entry = self
            .content_cache
            .get(&loc.block_id)
            .and_then(|entries| entries.get(loc.entry_idx as usize))
            .ok_or_else(|| error(format!("cold content entry missing for {reference}")))?
            .clone();
        let body = match entry.body {
            ColdContentBody::Raw(raw) => raw,
            ColdContentBody::Json(mut val) => {
                let mut blobs = BlobReader::new(connection, session, &self.manifest.blob_blocks);
                blobs.unintern_value(&mut val)?;
                serde_json::to_string(&val).map_err(error)?
            }
        };
        Ok(Some((entry.kind, body)))
    }

    pub(crate) fn array_content_ref(&self, array_id: &str, index: u64) -> Result<Option<String>> {
        let Ok(aid) = decode_hex32(array_id) else {
            return Ok(None);
        };
        let Some(loc) = self
            .manifest
            .array_index
            .iter()
            .find(|item| item.array_id == aid)
        else {
            return Ok(None);
        };
        let Some(hash) = loc.refs.get(index as usize) else {
            return Ok(None);
        };
        Ok(Some(blob32_to_hex(hash)?))
    }

    pub(crate) fn array_check(&self, array_id: &str, length: u64) -> bool {
        let Ok(aid) = decode_hex32(array_id) else {
            return false;
        };
        self.manifest
            .array_index
            .iter()
            .any(|item| item.array_id == aid && item.length == length && length > 0)
    }

    pub(super) fn decode_raw_branch_events(
        &self,
        connection: &Connection,
        session: &str,
        branch: &BranchManifest,
    ) -> Result<Vec<RawLogicalEvent>> {
        let mut blobs = BlobReader::new(connection, session, &self.manifest.blob_blocks);
        let mut out = Vec::new();
        for block_meta in &branch.blocks {
            let compressed = load_block_payload(connection, session, block_meta.block_id)?;
            let raw = zstd_decompress(&compressed)?;
            let block: ColdEventBlock = serde_json::from_slice(&raw).map_err(error)?;
            for mut entry in block.events {
                blobs.unintern_value(&mut entry.wire)?;
                let wire: WireEvent = serde_json::from_value(entry.wire).map_err(error)?;
                let context_render =
                    dim_agent_types::CONTEXT_RENDER_KEYS.contains(&entry.kind.as_str());
                let context_state =
                    dim_agent_types::CONTEXT_STATE_KEYS.contains(&entry.kind.as_str());
                out.push(RawLogicalEvent {
                    seq: entry.seq,
                    batch_end: wire.batch_end,
                    kind: entry.kind,
                    context_render,
                    context_state,
                    wire,
                });
            }
        }
        Ok(out)
    }
}

pub(super) fn decode_cold_blocks(
    connection: &Connection,
    session: &str,
    manifest: &ColdManifest,
    block_ids: &[u32],
    range: &RangeInclusive<u64>,
    reader: &mut Reader,
) -> Result<Vec<StoredEvent>> {
    if block_ids.is_empty() {
        return Ok(Vec::new());
    }
    reader.set_cold(Some(ColdContentLookup::new(manifest.clone())));
    let mut blobs = BlobReader::new(connection, session, &manifest.blob_blocks);
    let mut records = Vec::new();
    for &block_id in block_ids {
        let compressed = load_block_payload(connection, session, block_id)?;
        let raw = zstd_decompress(&compressed)?;
        let block: ColdEventBlock = serde_json::from_slice(&raw).map_err(error)?;
        for mut entry in block.events {
            if !range.contains(&entry.seq) {
                continue;
            }
            blobs.unintern_value(&mut entry.wire)?;
            let mut wire: WireEvent = serde_json::from_value(entry.wire).map_err(error)?;
            loop {
                reader.begin_hold();
                match reader.decode(connection, session, wire)? {
                    Ok(record) => {
                        records.push(record);
                        break;
                    }
                    Err(retry) => wire = retry,
                }
            }
        }
    }
    reader.set_cold(None);
    Ok(records)
}

pub(super) fn read_hot_range_sync(
    connection: &Connection,
    reader: &mut Reader,
    key: &TimelineKey,
    range: &RangeInclusive<u64>,
) -> Result<Vec<StoredEvent>> {
    if range.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Rows::fetch(connection, key, range)?;
    while !rows.advance(connection, &key.session_id, reader)? {
        reader.begin_hold();
    }
    rows.records(range, false)
}

pub(crate) fn read_cold_or_hybrid_range(
    connection: &Connection,
    reader: &mut Reader,
    key: &TimelineKey,
    range: &RangeInclusive<u64>,
    boundary: bool,
) -> Result<Option<Vec<StoredEvent>>> {
    let Some(manifest) = load_manifest(connection, &key.session_id)? else {
        return Ok(None);
    };
    let sealed_head = manifest.sealed_head(&key.branch_id);
    if sealed_head == 0 || *range.start() > sealed_head {
        return Ok(None);
    }
    let mut records = Vec::new();
    if let Some(branch) = manifest.branch(&key.branch_id) {
        let cold_end = (*range.end()).min(sealed_head);
        let cold_range = *range.start()..=cold_end;
        let block_ids: Vec<u32> = branch
            .blocks
            .iter()
            .filter(|b| b.last_seq >= *cold_range.start() && b.first_seq <= *cold_range.end())
            .map(|b| b.block_id)
            .collect();
        records.extend(decode_cold_blocks(
            connection,
            &key.session_id,
            &manifest,
            &block_ids,
            &cold_range,
            reader,
        )?);
    }
    if *range.end() > sealed_head {
        let hot_range = (sealed_head + 1).max(*range.start())..=*range.end();
        records.extend(read_hot_range_sync(connection, reader, key, &hot_range)?);
    }
    if boundary
        && records
            .last()
            .is_some_and(|record| record.batch_end > *range.end())
    {
        return Err(AgentError::InvalidInput(format!(
            "sequence {} is inside an atomic batch",
            range.end()
        )));
    }
    if boundary && *range.start() > 0 && records.len() as u64 != range.end() - range.start() + 1 {
        return Err(error("Timeline read contains a sequence gap"));
    }
    Ok(Some(records))
}

pub(crate) fn cold_batch_end_at(
    connection: &Connection,
    session: &str,
    branch_id: &str,
    sequence: u64,
) -> Result<Option<u64>> {
    let Some(manifest) = load_manifest(connection, session)? else {
        return Ok(None);
    };
    let Some(branch) = manifest.branch(branch_id) else {
        return Ok(None);
    };
    if sequence == 0 || sequence > branch.sealed_head {
        return Ok(None);
    }
    let idx = branch
        .batch_spans
        .partition_point(|&(start, _)| start <= sequence);
    if idx > 0 {
        let (start, end) = branch.batch_spans[idx - 1];
        if sequence >= start && sequence <= end {
            return Ok(Some(end));
        }
    }
    Ok(Some(sequence))
}

pub(crate) fn cold_latest_snapshot(
    connection: &Connection,
    session: &str,
    branch_id: &str,
    through: u64,
    interpreter: &str,
) -> Result<Option<RecoverySnapshot>> {
    let Some(manifest) = load_manifest(connection, session)? else {
        return Ok(None);
    };
    let found = manifest
        .snapshots
        .iter()
        .filter(|s| {
            s.branch_id == branch_id && s.sequence <= through && s.interpreter == interpreter
        })
        .max_by_key(|s| s.sequence);
    let Some(snap) = found else {
        return Ok(None);
    };
    let event_id = decode_event_id(snap.uuid_id, &snap.event_id)?;
    Ok(Some(RecoverySnapshot {
        sequence: snap.sequence,
        event_id,
        interpreter: snap.interpreter.clone(),
        state: snap.state.clone(),
    }))
}
