use super::{
    ArrayLocator, BLOCK_KIND_BLOB, BLOCK_KIND_CONTENT, BLOCK_KIND_EVENT, BranchManifest,
    BranchSummaryFacts, COLD_ZSTD_LEVEL, ColdContentBlock, ColdContentBody, ColdContentEntry,
    ColdEventBlock, ColdEventEntry, ColdManifest, ColdSnapshot, ContentLocator, EventBlockMeta,
    EventIdEntry, TrigramBloom, intern::BlobPool, load_manifest, zstd_compress,
};
use crate::storage::{
    codec::WireEvent,
    compact::{decode_hex32, encode_event_id},
    sqlite::error,
    text,
};
use dim_agent_runtime::{Result, TimelineKey};
use dim_agent_types::{ROOT_BRANCH_ID, RecoverySnapshot};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const EVENT_BLOCK_TARGET_BYTES: usize = 256 * 1024;
const CONTENT_BLOCK_TARGET_BYTES: usize = 256 * 1024;

pub(super) struct RawLogicalEvent {
    pub seq: u64,
    pub batch_end: u64,
    pub kind: String,
    pub context_render: bool,
    pub context_state: bool,
    pub wire: WireEvent,
}

pub(super) struct SessionInput {
    pub branch_events: BTreeMap<String, Vec<RawLogicalEvent>>,
    pub content: BTreeMap<[u8; 32], (String, String)>,
    pub arrays: BTreeMap<[u8; 32], (u64, Vec<[u8; 32]>)>,
    pub snapshots: Vec<ColdSnapshot>,
}

pub(super) struct EncodedPack {
    pub sealed_branches_json: String,
    pub branch_summary_json: String,
    pub manifest_bytes: Vec<u8>,
    pub blocks: Vec<(u32, i64, Vec<u8>)>,
    pub events_sealed: u64,
    pub content_sealed: u64,
    pub blobs_interned: u64,
}

#[derive(Default)]
struct EventBlockBuilder {
    entries: Vec<ColdEventEntry>,
    bytes: usize,
    kinds: BTreeSet<String>,
    reqs: BTreeSet<String>,
    data_texts: Vec<String>,
    delta_texts: Vec<String>,
    render: bool,
    state: bool,
    has_user: bool,
    interrupt: bool,
    first_seq: u64,
    last_seq: u64,
}

impl EventBlockBuilder {
    fn flush(
        &mut self,
        next_block_id: &mut u32,
        metas: &mut Vec<EventBlockMeta>,
        out_blocks: &mut Vec<(u32, i64, Vec<u8>)>,
    ) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let id = *next_block_id;
        *next_block_id += 1;
        let raw = serde_json::to_vec(&ColdEventBlock {
            events: std::mem::take(&mut self.entries),
        })
        .map_err(error)?;
        out_blocks.push((id, BLOCK_KIND_EVENT, zstd_compress(&raw, COLD_ZSTD_LEVEL)?));
        metas.push(EventBlockMeta {
            block_id: id,
            first_seq: self.first_seq,
            last_seq: self.last_seq,
            kinds: std::mem::take(&mut self.kinds).into_iter().collect(),
            has_context_render: std::mem::take(&mut self.render),
            has_context_state: std::mem::take(&mut self.state),
            has_user: std::mem::take(&mut self.has_user),
            has_branch_interrupt: std::mem::take(&mut self.interrupt),
            request_ids: std::mem::take(&mut self.reqs).into_iter().collect(),
            data_bloom: TrigramBloom::build(&self.data_texts),
            delta_bloom: TrigramBloom::build(&self.delta_texts),
        });
        self.data_texts.clear();
        self.delta_texts.clear();
        self.bytes = 0;
        Ok(())
    }
}

fn last_199_chars(text: &str) -> String {
    match 199usize
        .checked_sub(1)
        .and_then(|index| text.char_indices().rev().nth(index))
    {
        Some((start, _)) => text[start..].to_owned(),
        None => text.to_owned(),
    }
}

fn expand_data_for_bloom(
    wire: &WireEvent,
    content: &BTreeMap<[u8; 32], (String, String)>,
    arrays: &BTreeMap<[u8; 32], (u64, Vec<[u8; 32]>)>,
) -> String {
    let mut data = wire.event.get("data").cloned().unwrap_or(Value::Null);
    if let Some(changes) = &wire.changes
        && let Ok(array_id) = decode_hex32(&changes.id)
        && let Some((_, refs)) = arrays.get(&array_id)
    {
        let mut values = Vec::with_capacity(refs.len());
        for elem_hash in refs {
            if let Some((_, elem_body)) = content.get(elem_hash)
                && let Ok(parsed) = serde_json::from_str::<Value>(elem_body)
                && let Some(val) = parsed.get("value")
            {
                values.push(val.clone());
            }
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("changes".into(), Value::Array(values));
        }
    }
    if let Some(resp_ref) = &wire.response_output
        && let Ok(resp_hash) = decode_hex32(resp_ref)
        && let Some((_, resp_body)) = content.get(&resp_hash)
        && let Ok(parsed) = serde_json::from_str::<Value>(resp_body)
        && let Some(obj) = data.as_object_mut()
    {
        obj.insert("response_output".into(), parsed);
    }
    data.to_string()
}

fn flush_content_block(
    next_block_id: &mut u32,
    cur_content: &mut Vec<ColdContentEntry>,
    content_index: &mut Vec<ContentLocator>,
    blocks: &mut Vec<(u32, i64, Vec<u8>)>,
) -> Result<()> {
    if cur_content.is_empty() {
        return Ok(());
    }
    let block_id = *next_block_id;
    *next_block_id += 1;
    for (idx, item) in cur_content.iter().enumerate() {
        content_index.push(ContentLocator {
            hash: item.hash,
            block_id,
            entry_idx: idx as u32,
        });
    }
    let raw = serde_json::to_vec(&ColdContentBlock {
        entries: std::mem::take(cur_content),
    })
    .map_err(error)?;
    blocks.push((
        block_id,
        BLOCK_KIND_CONTENT,
        zstd_compress(&raw, COLD_ZSTD_LEVEL)?,
    ));
    Ok(())
}

pub(super) fn encode_session_pack(input: SessionInput) -> Result<EncodedPack> {
    let mut blobs = BlobPool::default();
    let mut blocks: Vec<(u32, i64, Vec<u8>)> = Vec::new();
    let mut next_block_id = 0u32;

    let mut branch_manifests = Vec::with_capacity(input.branch_events.len());
    let mut sealed_branches = BTreeMap::new();
    let mut summary = BranchSummaryFacts::default();
    let mut ended_set = BTreeSet::new();
    let mut failed_set = BTreeSet::new();
    let mut total_events = 0u64;

    for (branch_id, events) in input.branch_events {
        let sealed_head = events.last().map_or(0, |event| event.seq);
        sealed_branches.insert(branch_id.clone(), sealed_head);
        let mut block_metas = Vec::new();
        let mut batch_spans = Vec::new();
        let mut event_ids = Vec::with_capacity(events.len());
        let mut delta_tails: HashMap<String, String> = HashMap::new();
        let mut builder = EventBlockBuilder::default();

        for item in events {
            total_events += 1;
            if item.batch_end > item.seq
                && batch_spans.last().is_none_or(|&(_, end)| item.seq > end)
            {
                batch_spans.push((item.seq, item.batch_end));
            }
            if let Some(id_str) = item.wire.event.get("id").and_then(Value::as_str) {
                let (flag, raw_id) = encode_event_id(id_str);
                event_ids.push(EventIdEntry {
                    seq: item.seq,
                    uuid: flag as u8,
                    id: raw_id,
                });
            }
            if branch_id != ROOT_BRANCH_ID && item.kind == "branch/end" {
                ended_set.insert(branch_id.clone());
            }
            if branch_id == ROOT_BRANCH_ID {
                match item.kind.as_str() {
                    "session/forked" => {
                        summary.forked_at = Some(item.seq);
                    }
                    "branch/default" => {
                        let target = item
                            .wire
                            .event
                            .get("data")
                            .and_then(|d| d.get("branch"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let corrupt = target.is_none();
                        summary.default_branch = Some((item.seq, target, corrupt));
                    }
                    "branch/create-failed" => {
                        match item
                            .wire
                            .event
                            .get("data")
                            .and_then(|d| d.get("branch"))
                            .and_then(Value::as_str)
                        {
                            Some(branch) => {
                                failed_set.insert(branch.to_owned());
                            }
                            None => summary.failed_children_corrupt = true,
                        }
                    }
                    _ => {}
                }
            }

            let data = item.wire.event.get("data");
            let req_id = data
                .and_then(|d| d.get("request_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_user = data
                .and_then(Value::as_object)
                .is_some_and(|m| m.contains_key("user"));
            let is_interrupt = item.kind == "stop/interrupt"
                && data.and_then(|d| d.get("scope")).and_then(Value::as_str) == Some("branch");

            let bloom_data = text::indexed(&item.kind, "data")
                .then(|| expand_data_for_bloom(&item.wire, &input.content, &input.arrays));
            let bloom_delta = if item.kind == "step/text" {
                if let (Some(req), Some(delta)) = (
                    req_id.as_deref(),
                    data.and_then(|d| d.get("delta")).and_then(Value::as_str),
                ) {
                    let prev = delta_tails.get(req).map(String::as_str).unwrap_or("");
                    let mut combined = String::with_capacity(prev.len() + delta.len());
                    combined.push_str(prev);
                    combined.push_str(delta);
                    delta_tails.insert(req.to_owned(), last_199_chars(&combined));
                    Some(combined)
                } else {
                    None
                }
            } else {
                None
            };

            let mut wire_val = serde_json::to_value(&item.wire).map_err(error)?;
            blobs.intern_value(&mut wire_val)?;
            let est_size = serde_json::to_vec(&wire_val).map_err(error)?.len();

            if !builder.entries.is_empty() && builder.bytes + est_size > EVENT_BLOCK_TARGET_BYTES {
                builder.flush(&mut next_block_id, &mut block_metas, &mut blocks)?;
            }
            if builder.entries.is_empty() {
                builder.first_seq = item.seq;
            }
            builder.last_seq = item.seq;
            builder.bytes += est_size;
            builder.kinds.insert(item.kind.clone());
            if let Some(req) = req_id {
                builder.reqs.insert(req);
            }
            if let Some(text) = bloom_data {
                builder.data_texts.push(text);
            }
            if let Some(text) = bloom_delta {
                builder.delta_texts.push(text);
            }
            builder.render |= item.context_render;
            builder.state |= item.context_state;
            builder.has_user |= is_user;
            builder.interrupt |= is_interrupt;
            builder.entries.push(ColdEventEntry {
                seq: item.seq,
                kind: item.kind,
                wire: wire_val,
            });
        }

        builder.flush(&mut next_block_id, &mut block_metas, &mut blocks)?;
        branch_manifests.push(BranchManifest {
            branch_id,
            sealed_head,
            blocks: block_metas,
            batch_spans,
            event_ids,
        });
    }

    summary.ended_branches = ended_set.into_iter().collect();
    summary.failed_children = failed_set.into_iter().collect();

    let mut content_index = Vec::with_capacity(input.content.len());
    let mut cur_content: Vec<ColdContentEntry> = Vec::new();
    let mut cur_content_bytes = 0usize;
    let content_count = input.content.len() as u64;

    for (hash, (kind, body)) in input.content {
        let cold_body = match serde_json::from_str::<Value>(&body) {
            Ok(mut parsed) => {
                if serde_json::to_string(&parsed).map_err(error)? == body {
                    blobs.intern_value(&mut parsed)?;
                    ColdContentBody::Json(parsed)
                } else {
                    ColdContentBody::Raw(body)
                }
            }
            Err(_) => ColdContentBody::Raw(body),
        };
        let entry = ColdContentEntry {
            hash,
            kind,
            body: cold_body,
        };
        let est = serde_json::to_vec(&entry).map_err(error)?.len();
        if !cur_content.is_empty() && cur_content_bytes + est > CONTENT_BLOCK_TARGET_BYTES {
            flush_content_block(
                &mut next_block_id,
                &mut cur_content,
                &mut content_index,
                &mut blocks,
            )?;
            cur_content_bytes = 0;
        }
        cur_content_bytes += est;
        cur_content.push(entry);
    }
    flush_content_block(
        &mut next_block_id,
        &mut cur_content,
        &mut content_index,
        &mut blocks,
    )?;
    content_index.sort_by_key(|loc| loc.hash);

    let array_index = input
        .arrays
        .into_iter()
        .map(|(array_id, (length, refs))| ArrayLocator {
            array_id,
            length,
            refs,
        })
        .collect();

    let blobs_interned = blobs.len() as u64;
    let encoded_blobs = blobs.into_blocks(next_block_id, COLD_ZSTD_LEVEL)?;
    let blob_blocks = encoded_blobs.metas;
    for (block_id, payload) in encoded_blobs.blocks {
        blocks.push((block_id, BLOCK_KIND_BLOB, payload));
    }

    let manifest = ColdManifest {
        branches: branch_manifests,
        content_index,
        array_index,
        blob_blocks,
        snapshots: input.snapshots,
    };
    let manifest_raw = serde_json::to_vec(&manifest).map_err(error)?;
    let manifest_bytes = zstd_compress(&manifest_raw, COLD_ZSTD_LEVEL)?;

    Ok(EncodedPack {
        sealed_branches_json: serde_json::to_string(&sealed_branches).map_err(error)?,
        branch_summary_json: serde_json::to_string(&summary).map_err(error)?,
        manifest_bytes,
        blocks,
        events_sealed: total_events,
        content_sealed: content_count,
        blobs_interned,
    })
}

pub(super) fn write_encoded_pack(
    tx: &Connection,
    session_id: &str,
    pack: &EncodedPack,
) -> Result<()> {
    tx.execute(
        "DELETE FROM timeline_cold_blocks WHERE session_id = ?1",
        [session_id],
    )
    .map_err(error)?;
    tx.execute(
        "INSERT OR REPLACE INTO timeline_cold_packs \
         (session_id, pack_version, sealed_branches, branch_summary, manifest) \
         VALUES (?1, 1, ?2, ?3, ?4)",
        params![
            session_id,
            pack.sealed_branches_json,
            pack.branch_summary_json,
            pack.manifest_bytes,
        ],
    )
    .map_err(error)?;
    let mut insert_block = tx
        .prepare_cached(
            "INSERT INTO timeline_cold_blocks (session_id, block_id, kind, payload) \
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(error)?;
    for (block_id, kind, payload) in &pack.blocks {
        insert_block
            .execute(params![session_id, i64::from(*block_id), kind, payload])
            .map_err(error)?;
    }
    Ok(())
}

pub(crate) fn save_cold_snapshot(
    connection: &Connection,
    key: &TimelineKey,
    snapshot: &RecoverySnapshot,
    uuid_id: i64,
    event_id: &[u8],
) -> Result<bool> {
    let Some(mut manifest) = load_manifest(connection, &key.session_id)? else {
        return Ok(false);
    };
    let Some(branch) = manifest.branch(&key.branch_id) else {
        return Ok(false);
    };
    if snapshot.sequence > branch.sealed_head {
        return Ok(false);
    }
    let matches = branch
        .event_ids
        .binary_search_by_key(&snapshot.sequence, |entry| entry.seq)
        .ok()
        .is_some_and(|idx| {
            let entry = &branch.event_ids[idx];
            i64::from(entry.uuid) == uuid_id && entry.id.as_slice() == event_id
        });
    if !matches {
        return Err(error("snapshot anchor is not the identified event"));
    }
    let entry = ColdSnapshot {
        branch_id: key.branch_id.clone(),
        sequence: snapshot.sequence,
        interpreter: snapshot.interpreter.clone(),
        uuid_id,
        event_id: event_id.to_vec(),
        state: snapshot.state.clone(),
    };
    if let Some(existing) = manifest.snapshots.iter_mut().find(|s| {
        s.branch_id == entry.branch_id
            && s.interpreter == entry.interpreter
            && s.sequence == entry.sequence
    }) {
        *existing = entry;
    } else {
        manifest.snapshots.push(entry);
    }
    let raw = serde_json::to_vec(&manifest).map_err(error)?;
    let compressed = zstd_compress(&raw, COLD_ZSTD_LEVEL)?;
    connection
        .prepare_cached("UPDATE timeline_cold_packs SET manifest = ?2 WHERE session_id = ?1")
        .map_err(error)?
        .execute(params![key.session_id, compressed])
        .map_err(error)?;
    Ok(true)
}
