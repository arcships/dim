use super::{BlobBlockMeta, zstd_compress, zstd_decompress};
use crate::storage::sqlite::error;
use dim_agent_runtime::Result;
use rusqlite::Connection;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const INTERN_MIN_STRING_BYTES: usize = 128;
const INTERN_MIN_OBJECT_BYTES: usize = 256;
const BLOB_BLOCK_TARGET_BYTES: usize = 512 * 1024;
const REF_KEY: &str = "$b";
const ESCAPE_KEY: &str = "$e";
const TAG_STRING: u8 = 0;
const TAG_JSON: u8 = 1;

fn encode_blob_block(entries: &[Vec<u8>]) -> Result<Vec<u8>> {
    let count = u32::try_from(entries.len()).map_err(error)?;
    let total: usize = 4 + entries.iter().map(|b| 4 + b.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&count.to_le_bytes());
    for entry in entries {
        let len = u32::try_from(entry.len()).map_err(error)?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(entry);
    }
    Ok(out)
}

fn decode_blob_block(raw: &[u8]) -> Result<Vec<Vec<u8>>> {
    if raw.len() < 4 {
        return Err(error("truncated cold blob block header"));
    }
    let count = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
    let mut pos = 4usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 4 > raw.len() {
            return Err(error("truncated cold blob entry length"));
        }
        let len = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + len > raw.len() {
            return Err(error("truncated cold blob entry payload"));
        }
        entries.push(raw[pos..pos + len].to_vec());
        pos += len;
    }
    Ok(entries)
}

pub(super) struct EncodedBlobPool {
    pub metas: Vec<BlobBlockMeta>,
    pub blocks: Vec<(u32, Vec<u8>)>,
}

#[derive(Default)]
pub(super) struct BlobPool {
    by_hash: HashMap<[u8; 32], u32>,
    blobs: Vec<Vec<u8>>,
}

impl BlobPool {
    fn intern_tagged(&mut self, tag: u8, payload: &[u8]) -> u32 {
        let mut hasher = Sha256::new();
        hasher.update([tag]);
        hasher.update(payload);
        let digest: [u8; 32] = hasher.finalize().into();
        if let Some(&id) = self.by_hash.get(&digest) {
            return id;
        }
        let id = u32::try_from(self.blobs.len()).expect("blob pool exceeds u32");
        let mut entry = Vec::with_capacity(1 + payload.len());
        entry.push(tag);
        entry.extend_from_slice(payload);
        self.blobs.push(entry);
        self.by_hash.insert(digest, id);
        id
    }

    pub(super) fn intern_value(&mut self, value: &mut Value) -> Result<()> {
        match value {
            Value::String(text) => {
                if text.len() >= INTERN_MIN_STRING_BYTES {
                    let id = self.intern_tagged(TAG_STRING, text.as_bytes());
                    let mut map = Map::with_capacity(1);
                    map.insert(REF_KEY.to_owned(), Value::from(id));
                    *value = Value::Object(map);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.intern_value(item)?;
                }
            }
            Value::Object(map) => {
                let needs_escape =
                    map.len() == 1 && (map.contains_key(REF_KEY) || map.contains_key(ESCAPE_KEY));
                for entry in map.values_mut() {
                    self.intern_value(entry)?;
                }
                if needs_escape {
                    let inner = std::mem::replace(value, Value::Null);
                    let mut wrapper = Map::with_capacity(1);
                    wrapper.insert(ESCAPE_KEY.to_owned(), inner);
                    *value = Value::Object(wrapper);
                } else if map.len() >= 2 && should_intern_object(map) {
                    let encoded = serde_json::to_vec(&*value).map_err(error)?;
                    if encoded.len() >= INTERN_MIN_OBJECT_BYTES {
                        let id = self.intern_tagged(TAG_JSON, &encoded);
                        let mut ref_map = Map::with_capacity(1);
                        ref_map.insert(REF_KEY.to_owned(), Value::from(id));
                        *value = Value::Object(ref_map);
                    }
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
        Ok(())
    }

    pub(super) fn len(&self) -> usize {
        self.blobs.len()
    }

    pub(super) fn into_blocks(self, start_block_id: u32, level: i32) -> Result<EncodedBlobPool> {
        let mut metas = Vec::new();
        let mut blocks = Vec::new();
        let mut next_block_id = start_block_id;
        let mut first_blob = 0u32;
        let mut current: Vec<Vec<u8>> = Vec::new();
        let mut current_bytes = 0usize;

        for blob in self.blobs {
            if !current.is_empty() && current_bytes + blob.len() > BLOB_BLOCK_TARGET_BYTES {
                let count = u32::try_from(current.len()).map_err(error)?;
                let raw = encode_blob_block(&current)?;
                current.clear();
                blocks.push((next_block_id, zstd_compress(&raw, level)?));
                metas.push(BlobBlockMeta {
                    block_id: next_block_id,
                    first_blob,
                    count,
                });
                next_block_id += 1;
                first_blob += count;
                current_bytes = 0;
            }
            current_bytes += blob.len();
            current.push(blob);
        }
        if !current.is_empty() {
            let count = u32::try_from(current.len()).map_err(error)?;
            let raw = encode_blob_block(&current)?;
            blocks.push((next_block_id, zstd_compress(&raw, level)?));
            metas.push(BlobBlockMeta {
                block_id: next_block_id,
                first_blob,
                count,
            });
        }
        Ok(EncodedBlobPool { metas, blocks })
    }
}

fn should_intern_object(map: &Map<String, Value>) -> bool {
    map.contains_key("inputSchema")
        || map.contains_key("capabilities")
        || map.contains_key("counter")
        || map.contains_key("providerId")
        || map.contains_key("command")
        || map.contains_key("configuration")
}

pub(super) struct BlobReader<'a> {
    connection: &'a Connection,
    session: &'a str,
    metas: &'a [BlobBlockMeta],
    cache: HashMap<u32, Vec<Vec<u8>>>,
}

impl<'a> BlobReader<'a> {
    pub(super) fn new(
        connection: &'a Connection,
        session: &'a str,
        metas: &'a [BlobBlockMeta],
    ) -> Self {
        Self {
            connection,
            session,
            metas,
            cache: HashMap::new(),
        }
    }

    fn load_blob(&mut self, id: u32) -> Result<Value> {
        let idx = self
            .metas
            .partition_point(|meta| meta.first_blob + meta.count <= id);
        let meta = self
            .metas
            .get(idx)
            .filter(|meta| id >= meta.first_blob && id < meta.first_blob + meta.count)
            .ok_or_else(|| error(format!("missing cold blob {id}")))?;
        let block_id = meta.block_id;
        let offset = (id - meta.first_blob) as usize;
        if !self.cache.contains_key(&block_id) {
            let compressed = super::load_block_payload(self.connection, self.session, block_id)?;
            let raw = zstd_decompress(&compressed)?;
            let decoded = decode_blob_block(&raw)?;
            self.cache.insert(block_id, decoded);
        }
        let bytes = self
            .cache
            .get(&block_id)
            .and_then(|entries| entries.get(offset))
            .ok_or_else(|| error(format!("cold blob {id} out of range in block {block_id}")))?;
        let (&tag, payload) = bytes
            .split_first()
            .ok_or_else(|| error(format!("empty cold blob {id}")))?;
        match tag {
            TAG_STRING => {
                let text = std::str::from_utf8(payload).map_err(error)?;
                Ok(Value::String(text.to_owned()))
            }
            TAG_JSON => serde_json::from_slice(payload).map_err(error),
            _ => Err(error(format!("invalid cold blob tag {tag} for blob {id}"))),
        }
    }

    pub(super) fn unintern_value(&mut self, value: &mut Value) -> Result<()> {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.unintern_value(item)?;
                }
            }
            Value::Object(map) => {
                if map.len() == 1 {
                    if let Some(id) = map.get(REF_KEY).and_then(Value::as_u64) {
                        let id = u32::try_from(id).map_err(error)?;
                        let mut resolved = self.load_blob(id)?;
                        self.unintern_value(&mut resolved)?;
                        *value = resolved;
                        return Ok(());
                    }
                    if let Some(inner) = map.remove(ESCAPE_KEY) {
                        *value = inner;
                        if let Value::Object(inner_map) = value {
                            for entry in inner_map.values_mut() {
                                self.unintern_value(entry)?;
                            }
                        }
                        return Ok(());
                    }
                }
                for entry in map.values_mut() {
                    self.unintern_value(entry)?;
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
        Ok(())
    }
}
