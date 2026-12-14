mod bloom;
mod intern;
mod pack;
mod query;
mod read;
mod seal;

use super::sqlite::error;
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use dim_agent_runtime::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;

pub(super) mod b64_bytes {
    use super::*;

    pub(super) fn serialize<S: Serializer>(
        bytes: &[u8],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD_NO_PAD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD_NO_PAD
            .decode(encoded)
            .map_err(serde::de::Error::custom)
    }
}

pub(super) mod b64_hash32 {
    use super::*;

    pub(super) fn serialize<S: Serializer>(
        hash: &[u8; 32],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD_NO_PAD.encode(hash))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<[u8; 32], D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let decoded = STANDARD_NO_PAD
            .decode(encoded)
            .map_err(serde::de::Error::custom)?;
        decoded
            .try_into()
            .map_err(|_| serde::de::Error::custom("expected 32-byte hash"))
    }
}

pub(super) mod b64_hash32_vec {
    use super::*;

    pub(super) fn serialize<S: Serializer>(
        hashes: &[[u8; 32]],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mut buf = Vec::with_capacity(hashes.len() * 32);
        for h in hashes {
            buf.extend_from_slice(h);
        }
        serializer.serialize_str(&STANDARD_NO_PAD.encode(buf))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<[u8; 32]>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        let decoded = STANDARD_NO_PAD
            .decode(encoded)
            .map_err(serde::de::Error::custom)?;
        if !decoded.len().is_multiple_of(32) {
            return Err(serde::de::Error::custom("expected multiple of 32 bytes"));
        }
        Ok(decoded.as_chunks::<32>().0.to_vec())
    }
}

use bloom::TrigramBloom;
pub(super) use pack::save_cold_snapshot;
pub(super) use query::execute_cold_or_hybrid_query;
pub(super) use read::{
    ColdContentLookup, cold_batch_end_at, cold_latest_snapshot, read_cold_or_hybrid_range,
};
pub(super) use seal::write_forked_cold_prefix;
pub use seal::{SealOutcome, SealedStore, seal_session, seal_store};

pub(super) const BLOCK_KIND_EVENT: i64 = 0;
pub(super) const BLOCK_KIND_CONTENT: i64 = 1;
pub(super) const BLOCK_KIND_BLOB: i64 = 2;
pub(super) const COLD_ZSTD_LEVEL: i32 = 6;

pub(super) const SCHEMA: &[(&str, &str)] = &[
    (
        "timeline_cold_packs",
        "CREATE TABLE timeline_cold_packs (session_id TEXT NOT NULL PRIMARY KEY REFERENCES agent_sessions(session_id), pack_version INTEGER NOT NULL CHECK (pack_version = 1), sealed_branches TEXT NOT NULL, branch_summary TEXT NOT NULL, manifest BLOB NOT NULL)",
    ),
    (
        "timeline_cold_blocks",
        "CREATE TABLE timeline_cold_blocks (session_id TEXT NOT NULL REFERENCES agent_sessions(session_id), block_id INTEGER NOT NULL CHECK (block_id >= 0), kind INTEGER NOT NULL CHECK (kind IN (0, 1, 2)), payload BLOB NOT NULL, PRIMARY KEY (session_id, block_id))",
    ),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct BranchSummaryFacts {
    pub ended_branches: Vec<String>,
    pub default_branch: Option<(u64, Option<String>, bool)>,
    pub forked_at: Option<u64>,
    pub failed_children: Vec<String>,
    pub failed_children_corrupt: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColdManifest {
    pub branches: Vec<BranchManifest>,
    pub content_index: Vec<ContentLocator>,
    pub array_index: Vec<ArrayLocator>,
    pub blob_blocks: Vec<BlobBlockMeta>,
    pub snapshots: Vec<ColdSnapshot>,
}

impl ColdManifest {
    pub(super) fn branch(&self, branch_id: &str) -> Option<&BranchManifest> {
        self.branches
            .iter()
            .find(|branch| branch.branch_id == branch_id)
    }

    pub(super) fn sealed_head(&self, branch_id: &str) -> u64 {
        self.branch(branch_id)
            .map_or(0, |branch| branch.sealed_head)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EventIdEntry {
    pub seq: u64,
    pub uuid: u8,
    #[serde(with = "b64_bytes")]
    pub id: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BranchManifest {
    pub branch_id: String,
    pub sealed_head: u64,
    pub blocks: Vec<EventBlockMeta>,
    pub batch_spans: Vec<(u64, u64)>,
    pub event_ids: Vec<EventIdEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EventBlockMeta {
    pub block_id: u32,
    pub first_seq: u64,
    pub last_seq: u64,
    pub kinds: Vec<String>,
    pub has_context_render: bool,
    pub has_context_state: bool,
    pub has_user: bool,
    pub has_branch_interrupt: bool,
    pub request_ids: Vec<String>,
    pub data_bloom: TrigramBloom,
    pub delta_bloom: TrigramBloom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ContentLocator {
    #[serde(with = "b64_hash32")]
    pub hash: [u8; 32],
    pub block_id: u32,
    pub entry_idx: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ArrayLocator {
    #[serde(with = "b64_hash32")]
    pub array_id: [u8; 32],
    pub length: u64,
    #[serde(with = "b64_hash32_vec")]
    pub refs: Vec<[u8; 32]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BlobBlockMeta {
    pub block_id: u32,
    pub first_blob: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColdSnapshot {
    pub branch_id: String,
    pub sequence: u64,
    pub interpreter: String,
    pub uuid_id: i64,
    #[serde(with = "b64_bytes")]
    pub event_id: Vec<u8>,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColdEventEntry {
    pub seq: u64,
    pub kind: String,
    pub wire: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColdEventBlock {
    pub events: Vec<ColdEventEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColdContentEntry {
    #[serde(with = "b64_hash32")]
    pub hash: [u8; 32],
    pub kind: String,
    pub body: ColdContentBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum ColdContentBody {
    Json(serde_json::Value),
    Raw(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ColdContentBlock {
    pub entries: Vec<ColdContentEntry>,
}

pub(super) fn zstd_compress(bytes: &[u8], level: i32) -> Result<Vec<u8>> {
    zstd::bulk::compress(bytes, level).map_err(error)
}

pub(super) fn zstd_decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut decoder = zstd::stream::read::Decoder::new(bytes).map_err(error)?;
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(error)?;
    Ok(out)
}

pub(super) fn has_cold_pack(connection: &Connection, session: &str) -> Result<bool> {
    let present: bool = connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='timeline_cold_packs')",
        )
        .map_err(error)?
        .query_row([], |row| row.get(0))
        .map_err(error)?;
    if !present {
        return Ok(false);
    }
    connection
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM timeline_cold_packs WHERE session_id = ?1)")
        .map_err(error)?
        .query_row([session], |row| row.get(0))
        .map_err(error)
}

pub(super) fn load_manifest(
    connection: &Connection,
    session: &str,
) -> Result<Option<ColdManifest>> {
    if !has_cold_pack(connection, session)? {
        return Ok(None);
    }
    let bytes: Option<Vec<u8>> = connection
        .prepare_cached("SELECT manifest FROM timeline_cold_packs WHERE session_id = ?1")
        .map_err(error)?
        .query_row([session], |row| row.get(0))
        .optional()
        .map_err(error)?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let raw = zstd_decompress(&bytes)?;
    let manifest: ColdManifest = serde_json::from_slice(&raw).map_err(error)?;
    Ok(Some(manifest))
}

pub(super) fn load_branch_summary(
    connection: &Connection,
    session: &str,
) -> Result<Option<(BTreeMap<String, u64>, BranchSummaryFacts)>> {
    if !has_cold_pack(connection, session)? {
        return Ok(None);
    }
    let row: Option<(String, String)> = connection
        .prepare_cached(
            "SELECT sealed_branches, branch_summary FROM timeline_cold_packs WHERE session_id = ?1",
        )
        .map_err(error)?
        .query_row([session], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
        .map_err(error)?;
    let Some((branches_json, summary_json)) = row else {
        return Ok(None);
    };
    let sealed: BTreeMap<String, u64> = serde_json::from_str(&branches_json).map_err(error)?;
    let summary: BranchSummaryFacts = serde_json::from_str(&summary_json).map_err(error)?;
    Ok(Some((sealed, summary)))
}

pub(super) fn load_block_payload(
    connection: &Connection,
    session: &str,
    block_id: u32,
) -> Result<Vec<u8>> {
    connection
        .prepare_cached(
            "SELECT payload FROM timeline_cold_blocks WHERE session_id = ?1 AND block_id = ?2",
        )
        .map_err(error)?
        .query_row(params![session, i64::from(block_id)], |row| row.get(0))
        .optional()
        .map_err(error)?
        .ok_or_else(|| {
            error(format!(
                "missing cold block {block_id} for session {session}"
            ))
        })
}

pub(super) fn sealed_branch_head(
    connection: &Connection,
    session: &str,
    branch: &str,
) -> Result<u64> {
    if !has_cold_pack(connection, session)? {
        return Ok(0);
    }
    let json: Option<String> = connection
        .prepare_cached("SELECT sealed_branches FROM timeline_cold_packs WHERE session_id = ?1")
        .map_err(error)?
        .query_row([session], |row| row.get(0))
        .optional()
        .map_err(error)?;
    let Some(json) = json else {
        return Ok(0);
    };
    let map: BTreeMap<String, u64> = serde_json::from_str(&json).map_err(error)?;
    Ok(map.get(branch).copied().unwrap_or(0))
}
