use super::b64_bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const MIN_BYTES: usize = 64;
const MAX_BYTES: usize = 2048;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct TrigramBloom {
    #[serde(with = "b64_bytes")]
    bits: Vec<u8>,
}

fn hash_trigram(gram: [u8; 3], seed: u64) -> u64 {
    let mut x = ((gram[0] as u64) << 16) | ((gram[1] as u64) << 8) | (gram[2] as u64);
    x ^= seed;
    x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn is_indexable_term(term: &str) -> bool {
    (3..=200).contains(&term.len())
        && term
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'='))
}

impl TrigramBloom {
    pub(super) fn build<S: AsRef<str>>(texts: &[S]) -> Self {
        let mut grams: HashSet<[u8; 3]> = HashSet::new();
        for text in texts {
            let lower = text.as_ref().to_lowercase();
            let bytes = lower.as_bytes();
            if bytes.len() < 3 {
                continue;
            }
            for win in bytes.windows(3) {
                grams.insert([win[0], win[1], win[2]]);
            }
        }
        if grams.is_empty() {
            return Self { bits: Vec::new() };
        }
        let target_bytes = (grams.len().saturating_mul(2) / 8)
            .next_power_of_two()
            .clamp(MIN_BYTES, MAX_BYTES);
        let bit_mask = (target_bytes * 8 - 1) as u64;
        let mut bits = vec![0u8; target_bytes];
        for gram in grams {
            for seed in [
                0x517c_c1b7_2722_0a95,
                0x94d0_49bb_1331_11eb,
                0x2545_f491_4f6c_dd1d,
            ] {
                let idx = (hash_trigram(gram, seed) & bit_mask) as usize;
                bits[idx >> 3] |= 1u8 << (idx & 7);
            }
        }
        Self { bits }
    }

    pub(super) fn might_contain_term(&self, lower_term: &str) -> bool {
        let bytes = lower_term.as_bytes();
        if bytes.len() < 3 {
            return true;
        }
        if self.bits.is_empty() {
            return false;
        }
        let bit_mask = (self.bits.len() * 8 - 1) as u64;
        for win in bytes.windows(3) {
            let gram = [win[0], win[1], win[2]];
            for seed in [
                0x517c_c1b7_2722_0a95,
                0x94d0_49bb_1331_11eb,
                0x2545_f491_4f6c_dd1d,
            ] {
                let idx = (hash_trigram(gram, seed) & bit_mask) as usize;
                if (self.bits[idx >> 3] & (1u8 << (idx & 7))) == 0 {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn might_contain_terms(&self, terms: &[String]) -> bool {
        let mut checked_any = false;
        for term in terms {
            let lower = term.to_lowercase();
            if !is_indexable_term(&lower) {
                continue;
            }
            checked_any = true;
            if !self.might_contain_term(&lower) {
                return false;
            }
        }
        if !checked_any {
            return true;
        }
        true
    }

    pub(super) fn has_indexable_terms(terms: &[String]) -> bool {
        terms.iter().any(|t| is_indexable_term(&t.to_lowercase()))
    }
}
