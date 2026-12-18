//! Rolling hash used by Epic Games (a CRC-64-ECMA variation).
//!
//! Port of `legendary/utils/rolling_hash.py`. The algorithm is ported
//! exactly: the same polynomial, seed and byte-wise table-driven loop are
//! used, so [`get_hash`] is byte-compatible with the Python implementation.
//!
//! Deviations: the lookup table is built once and cached in a `OnceLock`
//! instead of a module-level mutable list. All arithmetic is performed on
//! `u64`, which naturally wraps modulo 2^64, matching Python's
//! `& 0xffffffffffffffff` mask.
use std::sync::OnceLock;

/// Polynomial for the CRC-64-ECMA variant Epic uses.
const HASH_POLY: u64 = 0xC96C5795D7870F42;

/// Builds the 256-entry lookup table exactly as `_init` does in Python.
fn build_hash_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    for orig in 0..256u64 {
        let mut i = orig;
        for _ in 0..8 {
            if i & 1 == 1 {
                i = (i >> 1) ^ HASH_POLY;
            } else {
                i >>= 1;
            }
        }
        table[orig as usize] = i;
    }
    table
}

/// Returns the lazily-initialized hash table.
fn hash_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(build_hash_table)
}

/// Computes the Epic rolling hash of `data`.
///
/// This is a direct port of `get_hash` from `legendary/utils/rolling_hash.py`.
pub fn get_hash(data: &[u8]) -> u64 {
    let table = hash_table();
    let mut h: u64 = 0;
    for &byte in data {
        h = ((h << 1) | (h >> 63)) ^ table[byte as usize];
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference vectors generated from the Python implementation.
    #[test]
    fn empty_input_hashes_to_zero() {
        assert_eq!(get_hash(b""), 0);
    }

    #[test]
    fn single_byte() {
        assert_eq!(get_hash(b"a"), 3219832958944941148);
    }

    #[test]
    fn short_inputs() {
        assert_eq!(get_hash(b"ab"), 3628518000046490576);
        assert_eq!(get_hash(b"abc"), 13591081480414639015);
    }

    #[test]
    fn longer_inputs() {
        assert_eq!(get_hash(b"hello world"), 15649571054887853785);
        assert_eq!(get_hash(b"The quick brown fox jumps over the lazy dog"), 6208375515280173320);
        assert_eq!(get_hash(b"legendary"), 3606855219109244898);
    }

    #[test]
    fn all_byte_values_hash_to_zero() {
        assert_eq!(get_hash(&(0..=255u8).collect::<Vec<_>>()), 0);
    }
}
