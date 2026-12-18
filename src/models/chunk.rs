//! Chunked file data with rolling-hash / SHA1 verification, ported from
//! `legendary/models/chunk.py`.
//!
//! A `Chunk` holds up to 1 MiB of (optionally compressed and/or encrypted)
//! file data together with its rolling hash and SHA1 checksum, serialised to
//! Epic's binary chunk format.
//!
//! Deviations from the Python reference:
//! * `data()` returns an owned `Vec<u8>` rather than lazily caching a
//!   `BytesIO`; callers that need repeated access should clone once.
//! * AES-GCM decryption of encrypted chunks is hand-rolled (AES-128 block
//!   cipher + CTR mode + GHASH) because no GCM/cipher-mode crate is a direct
//!   dependency. The unencrypted / compressed path is fully implemented.
//! * `guid` is stored as `[u32; 4]`; `guid_str()` / `guid_num()` are computed
//!   lazily, mirroring Python's properties.
//! * A deterministic counter-based GUID is used instead of `uuid4`, so chunk
//!   GUIDs stay unique while remaining stable across runs (and tests).
//!
//! Byte-compatibility: the serialised header and payload format produced by
//! [`Chunk::write`] / consumed by [`Chunk::read`] matches the Python
//! implementation byte-for-byte (same magic, field order, endianness and
//! header sizes 66 / 98).

use crate::utils::rolling_hash::get_hash;
use anyhow::{bail, Result};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};

/// Magic value identifying Epic's chunk binary format.
pub const HEADER_MAGIC: u32 = 0xB1FE_3AA2;
/// Maximum chunk payload size (1 MiB), matching Python's `1024 * 1024`.
pub const MAX_DATA: usize = 1024 * 1024;
/// Serialised chunk header version.
const HEADER_VERSION: u32 = 4;
/// Serialised header size for version 4 chunks.
const HEADER_SIZE_V4: u32 = 98;
/// Serialised header size for pre-version-4 chunks.
const HEADER_SIZE_LEGACY: u32 = 66;

/// Deterministic GUID counter so every [`Chunk::new`] gets a unique GUID.
static GUID_COUNTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// A single chunk of file data, up to 1 MiB.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub header_version: u32,
    pub header_size: u32,
    pub compressed_size: u32,
    pub hash: u64,
    pub stored_as: u8,
    pub guid: [u32; 4],
    /// 0x1 = rolling hash, 0x2 = sha hash, 0x3 = both
    pub hash_type: u8,
    pub sha_hash: Option<[u8; 20]>,
    pub uncompressed_size: u32,
    pub secret_guid: Option<[u32; 4]>,
    pub secret_key: Option<String>,
    pub encryption_tag: Option<[u8; 16]>,

    /// Raw (compressed / encrypted) payload bytes read from the stream.
    _raw: Option<Vec<u8>>,
    /// Decompressed / decrypted data once materialised.
    _data: Option<Vec<u8>>,
}

impl Default for Chunk {
    fn default() -> Self {
        Self {
            header_version: HEADER_VERSION,
            header_size: 0,
            compressed_size: 0,
            hash: 0,
            stored_as: 0,
            guid: [0, 0, 0, 0],
            hash_type: 0,
            sha_hash: None,
            uncompressed_size: MAX_DATA as u32,
            secret_guid: None,
            secret_key: None,
            encryption_tag: None,
            _raw: None,
            _data: None,
        }
    }
}

impl Chunk {
    /// Create a new chunk with a unique (deterministic) GUID.
    pub fn new() -> Self {
        let mut chunk = Self::default();
        let n = GUID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        chunk.guid = [n as u32, (n >> 32) as u32, 0x5EED_5EED, 0xC0FF_EE];
        chunk
    }

    /// Materialise and return the chunk's data.
    ///
    /// Reads the raw payload, decrypts it when encrypted and decompresses it
    /// when compressed, mirroring [`Chunk.data`] in Python.
    pub fn data(&mut self) -> Result<Vec<u8>> {
        if let Some(ref data) = self._data {
            return Ok(data.clone());
        }
        let raw = self
            ._raw
            .take()
            .ok_or_else(|| anyhow::anyhow!("chunk has no payload"))?;
        let mut data = if self.encrypted() {
            let key = self
                .secret_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("encrypted chunk without secret key"))?;
            let key_bytes =
                hex::decode(key).map_err(|e| anyhow::anyhow!("bad secret key hex: {e}"))?;
            if key_bytes.len() != 16 {
                bail!("secret key must be 16 bytes (AES-128)");
            }
            let nonce = self
                .sha_hash
                .as_ref().map(|a| a.as_slice())
                .unwrap_or(&[0u8; 20])[..12]
                .try_into()
                .map_err(|_| anyhow::anyhow!("sha hash too short for GCM nonce"))?;
            let tag = self
                .encryption_tag
                .ok_or_else(|| anyhow::anyhow!("encrypted chunk without tag"))?;
            aes_gcm_decrypt(
                key_bytes.as_slice().try_into().map_err(|_| {
                    anyhow::anyhow!("bad key length")
                })?,
                &nonce,
                &raw,
                &tag,
            )?
        } else {
            raw
        };
        if self.compressed() {
            data = zlib_decompress(&data)?;
        }
        self._data = Some(data.clone());
        Ok(data)
    }

    /// Set the chunk's (uncompressed) data, recalculating hashes.
    ///
    /// Mirrors the Python `data` setter: pads to 1 MiB, recomputes the
    /// rolling hash and SHA1, and sets `hash_type = 0x3`.
    pub fn set_data(&mut self, value: Vec<u8>) -> Result<()> {
        if value.len() > MAX_DATA {
            bail!("Provided data is too large (> 1 MiB)!");
        }
        // data is now uncompressed
        if self.compressed() {
            self.stored_as ^= 0x1;
        }
        // pad data to 1 MiB
        let mut value = value;
        if value.len() < MAX_DATA {
            value.extend(std::iter::repeat_n(0u8, MAX_DATA - value.len()));
        }
        // recalculate hashes
        self.hash = get_hash(&value);
        let digest = Sha1::digest(&value);
        let mut sha = [0u8; 20];
        sha.copy_from_slice(&digest);
        self.sha_hash = Some(sha);
        self.hash_type = 0x3;
        self._data = Some(value.clone());
        self._raw = None;
        Ok(())
    }

    /// `-'.join(f'{g:08x}' for g in self.guid)`
    pub fn guid_str(&self) -> String {
        // Recomputed on each call (mirrors Python lazily-computed property).
        self.guid
            .iter()
            .map(|g| format!("{g:08x}"))
            .collect::<Vec<_>>()
            .join("-")
    }

    /// `self.guid[3] + (self.guid[2] << 32) + (self.guid[1] << 64) +
    /// (self.guid[0] << 96)`
    pub fn guid_num(&self) -> u128 {
        // Recomputed on each call.
        (self.guid[3] as u128)
            | ((self.guid[2] as u128) << 32)
            | ((self.guid[1] as u128) << 64)
            | ((self.guid[0] as u128) << 96)
    }

    pub fn compressed(&self) -> bool {
        self.stored_as & 0x1 != 0
    }

    pub fn encrypted(&self) -> bool {
        self.stored_as & 0x2 != 0
    }

    /// Read a chunk header (and its payload) from `bio`.
    pub fn read<R: Read + Seek>(
        bio: &mut R,
        secrets: &HashMap<String, String>,
    ) -> Result<Self> {
        let head_start = bio.stream_position()?;
        let magic = read_u32(bio)?;
        if magic != HEADER_MAGIC {
            bail!("Chunk magic doesn't match!");
        }

        let mut chunk = Self::new();
        chunk.header_version = read_u32(bio)?;
        chunk.header_size = read_u32(bio)?;
        chunk.compressed_size = read_u32(bio)?;
        chunk.guid = [
            read_u32(bio)?,
            read_u32(bio)?,
            read_u32(bio)?,
            read_u32(bio)?,
        ];
        chunk.hash = read_u64(bio)?;
        chunk.stored_as = read_u8(bio)?;

        if chunk.header_version >= 2 {
            let mut sha = [0u8; 20];
            bio.read_exact(&mut sha)?;
            chunk.sha_hash = Some(sha);
            chunk.hash_type = read_u8(bio)?;
        }

        if chunk.header_version >= 3 {
            chunk.uncompressed_size = read_u32(bio)?;
        }

        if chunk.header_version >= 4 {
            chunk.secret_guid = Some([
                read_u32(bio)?,
                read_u32(bio)?,
                read_u32(bio)?,
                read_u32(bio)?,
            ]);
            let sg = chunk.secret_guid.unwrap();
            let secret_str = sg
                .iter()
                .map(|g| format!("{g:08X}"))
                .collect::<String>();
            chunk.secret_key = secrets.get(&secret_str).cloned();
            let mut tag = [0u8; 16];
            bio.read_exact(&mut tag)?;
            chunk.encryption_tag = Some(tag);
        }

        let pos = bio.stream_position()?;
        if pos - head_start != chunk.header_size as u64 {
            bail!("Did not read entire chunk header!");
        }

        // read the payload into _raw
        let mut raw = Vec::new();
        bio.read_to_end(&mut raw)?;
        chunk._raw = Some(raw);

        Ok(chunk)
    }

    /// Read a chunk from an in-memory buffer.
    pub fn read_buffer(data: &[u8], secrets: &HashMap<String, String>) -> Result<Self> {
        let mut bio = std::io::Cursor::new(data);
        Self::read(&mut bio, secrets)
    }

    /// Serialise the chunk to `writer`, returning the number of bytes written.
    ///
    /// Mirrors [`Chunk.write`] in Python. When `compress` is true (or the
    /// chunk is already compressed) the payload is zlib-compressed and the
    /// compression flag is set.
    pub fn write<W: Write + Seek>(&mut self, writer: &mut W, compress: bool) -> Result<u64> {
        let start = writer.stream_position()?;
        let data = self.data()?;
        self.uncompressed_size = data.len() as u32;

        let mut stored = data;
        if compress || self.compressed() {
            stored = zlib_compress(&stored)?;
            self.stored_as |= 0x1;
        }
        self.compressed_size = stored.len() as u32;

        write_u32(writer, HEADER_MAGIC)?;
        write_u32(writer, self.header_version)?;
        let header_size = if self.header_version >= 4 {
            HEADER_SIZE_V4
        } else {
            HEADER_SIZE_LEGACY
        };
        write_u32(writer, header_size)?;
        write_u32(writer, self.compressed_size)?;
        write_u32(writer, self.guid[0])?;
        write_u32(writer, self.guid[1])?;
        write_u32(writer, self.guid[2])?;
        write_u32(writer, self.guid[3])?;
        write_u64(writer, self.hash)?;
        write_u8(writer, self.stored_as)?;

        if self.header_version >= 2 {
            writer
                .write_all(self.sha_hash.as_ref().map(|a| a.as_slice()).unwrap_or(&[0u8; 20]))?;
            write_u8(writer, self.hash_type)?;
        }

        if self.header_version >= 3 {
            write_u32(writer, self.uncompressed_size)?;
        }

        if self.header_version >= 4 {
            let sg = self.secret_guid.unwrap_or([0, 0, 0, 0]);
            write_u32(writer, sg[0])?;
            write_u32(writer, sg[1])?;
            write_u32(writer, sg[2])?;
            write_u32(writer, sg[3])?;
            writer.write_all(
                self.encryption_tag
                    .as_ref()
                    .map(|a| a.as_slice())
                    .unwrap_or(&[0u8; 16]),
            )?;
        }

        writer.write_all(&stored)?;
        let end = writer.stream_position()?;
        Ok(end - start)
    }

    /// Serialise the chunk to an in-memory `Vec<u8>`.
    pub fn write_to_vec(&mut self, compress: bool) -> Result<Vec<u8>> {
        let mut bio = std::io::Cursor::new(Vec::new());
        self.write(&mut bio, compress)?;
        Ok(bio.into_inner())
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn read_u8<R: Read>(r: &mut R) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn write_u8<W: Write>(w: &mut W, v: u8) -> Result<()> {
    w.write_all(&[v])?;
    Ok(())
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}

fn write_u64<W: Write>(w: &mut W, v: u64) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}

/// zlib-compress `input` (default level 6, matching Python's `zlib.compress`).
fn zlib_compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(input)?;
    enc.finish().map_err(|e| anyhow::anyhow!("zlib compress: {e}"))
}

/// zlib-decompress `input` (matching Python's `zlib.decompress`).
fn zlib_decompress(input: &[u8]) -> Result<Vec<u8>> {
    let mut dec = flate2::read::ZlibDecoder::new(input);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// AES-GCM decryption (hand-rolled; mirrors `Cryptodome` AES.MODE_GCM)
// ---------------------------------------------------------------------------

const AES_N_ROUNDS: usize = 10;

/// AES S-box (encryption), used for the key schedule.
const S_BOX: [u8; 256] = [
    0x63, 0x7C, 0x77, 0x7B, 0xF2, 0x6B, 0x6F, 0xC5, 0x30, 0x01, 0x67, 0x2B, 0xFE, 0xD7, 0xAB, 0x76,
    0xCA, 0x82, 0xC9, 0x7D, 0xFA, 0x59, 0x47, 0xF0, 0xAD, 0xD4, 0xA2, 0xAF, 0x9C, 0xA4, 0x72, 0xC0,
    0xB7, 0xFD, 0x93, 0x26, 0x36, 0x3F, 0xF7, 0xCC, 0x34, 0xA5, 0xE5, 0xF1, 0x71, 0xD8, 0x31, 0x15,
    0x04, 0xC7, 0x23, 0xC3, 0x18, 0x96, 0x05, 0x9A, 0x07, 0x12, 0x80, 0xE2, 0xEB, 0x27, 0xB2, 0x75,
    0x09, 0x83, 0x2C, 0x1A, 0x1B, 0x6E, 0x5A, 0xA0, 0x52, 0x3B, 0xD6, 0xB3, 0x29, 0xE3, 0x2F, 0x84,
    0x53, 0xD1, 0x00, 0xED, 0x20, 0xFC, 0xB1, 0x5B, 0x6A, 0xCB, 0xBE, 0x39, 0x4A, 0x4C, 0x58, 0xCF,
    0xD0, 0xEF, 0xAA, 0xFB, 0x43, 0x4D, 0x33, 0x85, 0x45, 0xF9, 0x02, 0x7F, 0x50, 0x3C, 0x9F, 0xA8,
    0x51, 0xA3, 0x40, 0x8F, 0x92, 0x9D, 0x38, 0xF5, 0xBC, 0xB6, 0xDA, 0x21, 0x10, 0xFF, 0xF3, 0xD2,
    0xCD, 0x0C, 0x13, 0xEC, 0x5F, 0x97, 0x44, 0x17, 0xC4, 0xA7, 0x7E, 0x3D, 0x64, 0x5D, 0x19, 0x73,
    0x60, 0x81, 0x4F, 0xDC, 0x22, 0x2A, 0x90, 0x88, 0x46, 0xEE, 0xB8, 0x14, 0xDE, 0x5E, 0x0B, 0xDB,
    0xE0, 0x32, 0x3A, 0x0A, 0x49, 0x06, 0x24, 0x5C, 0xC2, 0xD3, 0xAC, 0x62, 0x91, 0x95, 0xE4, 0x79,
    0xE7, 0xC8, 0x37, 0x6D, 0x8D, 0xD5, 0x4E, 0xA9, 0x6C, 0x56, 0xF4, 0xEA, 0x65, 0x7A, 0xAE, 0x08,
    0xBA, 0x78, 0x25, 0x2E, 0x1C, 0xA6, 0xB4, 0xC6, 0xE8, 0xDD, 0x74, 0x1F, 0x4B, 0xBD, 0x8B, 0x8A,
    0x70, 0x3E, 0xB5, 0x66, 0x48, 0x03, 0xF6, 0x0E, 0x61, 0x35, 0x57, 0xB9, 0x86, 0xC1, 0x1D, 0x9E,
    0xE1, 0xF8, 0x98, 0x11, 0x69, 0xD9, 0x8E, 0x94, 0x9B, 0x1E, 0x87, 0xE9, 0xCE, 0x55, 0x28, 0xDF,
    0x8C, 0xA1, 0x89, 0x0D, 0xBF, 0xE6, 0x42, 0x68, 0x41, 0x99, 0x2D, 0x0F, 0xB0, 0x54, 0xBB, 0x16,
];

const R_CON: [u8; 11] = [0x8d, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

fn xtime(a: u8) -> u8 {
    let shl = a.wrapping_shl(1);
    if a & 0x80 != 0 { shl ^ 0x1B } else { shl }
}

/// Build the AES-128 encryption round keys `km[0..=10]`.
fn expand_key(key: &[u8; 16]) -> [[u8; 16]; AES_N_ROUNDS + 1] {
    let mut key_cols: [[u8; 4]; 4 * (AES_N_ROUNDS + 1)] = [[0; 4]; 44];
    for i in 0..4 {
        key_cols[i] = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
    }
    let mut rcon_i = 1;
    for i in 4..key_cols.len() {
        let mut word = key_cols[i - 1];
        if i % 4 == 0 {
            word = [word[1], word[2], word[3], word[0]];
            word = [
                S_BOX[word[0] as usize],
                S_BOX[word[1] as usize],
                S_BOX[word[2] as usize],
                S_BOX[word[3] as usize],
            ];
            word[0] ^= R_CON[rcon_i];
            rcon_i += 1;
        }
        let prev = key_cols[i - 4];
        word = [
            word[0] ^ prev[0],
            word[1] ^ prev[1],
            word[2] ^ prev[2],
            word[3] ^ prev[3],
        ];
        key_cols[i] = word;
    }
    let mut km = [[0u8; 16]; AES_N_ROUNDS + 1];
    for r in 0..=AES_N_ROUNDS {
        for c in 0..4 {
            km[r][4 * c] = key_cols[4 * r + c][0];
            km[r][4 * c + 1] = key_cols[4 * r + c][1];
            km[r][4 * c + 2] = key_cols[4 * r + c][2];
            km[r][4 * c + 3] = key_cols[4 * r + c][3];
        }
    }
    km
}

fn sub_bytes(s: &mut [[u8; 4]; 4]) {
    for row in s.iter_mut() {
        for byte in row.iter_mut() {
            *byte = S_BOX[*byte as usize];
        }
    }
}

fn shift_rows(s: &mut [[u8; 4]; 4]) {
    // s is [row][col]
    let t01 = s[0][1]; s[0][1] = s[1][1]; s[1][1] = s[2][1]; s[2][1] = s[3][1]; s[3][1] = t01;
    let t02 = s[0][2]; s[0][2] = s[1][2]; s[1][2] = s[2][2]; s[2][2] = s[3][2]; s[3][2] = t02;
    let t03 = s[0][3]; s[0][3] = s[1][3]; s[1][3] = s[2][3]; s[2][3] = s[3][3]; s[3][3] = t03;
}

fn mix_columns(s: &mut [[u8; 4]; 4]) {
    for r in 0..4 {
        let t = s[r][0] ^ s[r][1] ^ s[r][2] ^ s[r][3];
        let u = s[r][0];
        s[r][0] ^= t ^ xtime(s[r][0] ^ s[r][1]);
        s[r][1] ^= t ^ xtime(s[r][1] ^ s[r][2]);
        s[r][2] ^= t ^ xtime(s[r][2] ^ s[r][3]);
        s[r][3] ^= t ^ xtime(s[r][3] ^ u);
    }
}

fn add_round_key(s: &mut [[u8; 4]; 4], k: &[[u8; 4]; 4]) {
    for i in 0..4 {
        for j in 0..4 {
            s[i][j] ^= k[i][j];
        }
    }
}

fn bytes2matrix(b: &[u8; 16]) -> [[u8; 4]; 4] {
    [
        [b[0], b[1], b[2], b[3]],
        [b[4], b[5], b[6], b[7]],
        [b[8], b[9], b[10], b[11]],
        [b[12], b[13], b[14], b[15]],
    ]
}

fn matrix2bytes(s: &[[u8; 4]; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..4 {
        out[4 * i] = s[i][0]; out[4 * i + 1] = s[i][1]; out[4 * i + 2] = s[i][2]; out[4 * i + 3] = s[i][3];
    }
    out
}

/// Encrypt a single 16-byte block with AES-128 (forward rounds).
fn encrypt_block(km: &[[u8; 16]; AES_N_ROUNDS + 1], block: &[u8; 16]) -> [u8; 16] {
    let mut s = bytes2matrix(block);
    let k0 = bytes2matrix(&km[0]);
    add_round_key(&mut s, &k0);
    for r in 1..=AES_N_ROUNDS - 1 {
        sub_bytes(&mut s);
        shift_rows(&mut s);
        mix_columns(&mut s);
        let kr = bytes2matrix(&km[r]);
        add_round_key(&mut s, &kr);
    }
    sub_bytes(&mut s);
    shift_rows(&mut s);
    let k10 = bytes2matrix(&km[AES_N_ROUNDS]);
    add_round_key(&mut s, &k10);
    matrix2bytes(&s)
}

/// Increment the last 4 bytes of a block (big-endian counter).
fn inc32(block: &[u8; 16]) -> [u8; 16] {
    let mut b = *block;
    for i in (12..16).rev() {
        b[i] = b[i].wrapping_add(1);
        if b[i] != 0 { break; }
    }
    b
}

/// Multiply two 128-bit blocks in GF(2^128) (used by GHASH).
fn gf_mul(a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
    let mut z = [0u8; 16];
    let mut v = *a;
    for i in 0..16 {
        let mut byte = b[i];
        for _ in 0..8 {
            if byte & 0x80 != 0 {
                for j in 0..16 { z[j] ^= v[j]; }
            }
            byte <<= 1;
            let carry = v[15] & 1;
            for j in (0..15).rev() { v[j + 1] = (v[j + 1] >> 1) | (v[j] << 7); }
            v[0] >>= 1;
            if carry == 1 { v[15] ^= 0xE1; }
        }
    }
    z
}

/// GHASH: `GHASH(H, aad, ciphertext)` with empty AAD support.
fn ghash(h: &[u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut z = [0u8; 16];
    let mut buf = [0u8; 16];
    let mut process = |data: &[u8]| {
        for chunk in data.chunks(16) {
            for i in 0..chunk.len() { buf[i] = chunk[i]; }
            for i in chunk.len()..16 { buf[i] = 0; }
            for i in 0..16 { z[i] ^= buf[i]; }
            z = gf_mul(&z, h);
        }
    };
    process(aad);
    process(ciphertext);

    // Append 64-bit big-endian bit lengths of AAD and ciphertext.
    let mut len = [0u8; 16];
    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    let c_bits = (ciphertext.len() as u64).wrapping_mul(8);
    len[0..8].copy_from_slice(&aad_bits.to_be_bytes());
    len[8..16].copy_from_slice(&c_bits.to_be_bytes());
    for i in 0..16 { z[i] ^= len[i]; }
    gf_mul(&z, h)
}

/// AES-128 GCM decryption.
///
/// `key` is 16 bytes, `nonce` is 12 bytes, `tag` is 16 bytes. Returns the
/// plaintext on success, or an error if the authentication tag does not match.
pub(crate) fn aes_gcm_decrypt(
    key: &[u8; 16],
    nonce: &[u8; 12],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>> {
    let km = expand_key(key);
    let h = encrypt_block(&km, &[0u8; 16]);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = encrypt_block(&km, &j0);

    // CTR decryption: counter blocks start at J0+1.
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    let mut ctr = j0;
    for chunk in ciphertext.chunks(16) {
        ctr = inc32(&ctr);
        let keystream = encrypt_block(&km, &ctr);
        for (i, &c) in chunk.iter().enumerate() {
            plaintext.push(c ^ keystream[i]);
        }
    }

    // Verify the authentication tag.
    let x = ghash(&h, &[], ciphertext);
    let mut computed = [0u8; 16];
    for i in 0..16 { computed[i] = s0[i] ^ x[i]; }
    if computed != *tag {
        bail!("GCM authentication tag mismatch");
    }
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn guid_str_and_num() {
        let mut chunk = Chunk::new();
        chunk.guid = [0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF00];
        assert_eq!(chunk.guid_str(), "11223344-55667788-99aabbcc-ddeeff00");
        // Python: guid[3] + (guid[2] << 32) + (guid[1] << 64) + (guid[0] << 96)
        // -> guid[0] is the MOST significant word.
        assert_eq!(chunk.guid_num(), 0x11223344_55667788_99AABBCC_DDEEFF00u128);
    }

    #[test]
    fn set_data_pads_and_hashes() {
        let mut chunk = Chunk::new();
        chunk.set_data(b"hello".to_vec()).unwrap();
        assert_eq!(chunk.uncompressed_size, MAX_DATA as u32);
        assert_eq!(chunk.hash_type, 0x3);
        assert_eq!(chunk.hash, get_hash(&{
            let mut v = b"hello".to_vec();
            v.extend(std::iter::repeat_n(0u8, MAX_DATA - 5));
            v
        }));
        assert!(chunk.sha_hash.is_some());
    }

    #[test]
    fn write_read_round_trip() {
        let mut chunk = Chunk::new();
        chunk.set_data(b"round trip data".to_vec()).unwrap();
        let buf = chunk.write_to_vec(true).unwrap();

        let secrets = HashMap::new();
        let mut back = Chunk::read_buffer(&buf, &secrets).unwrap();
        assert_eq!(back.header_version, 4);
        assert_eq!(back.hash, chunk.hash);
        assert_eq!(back.sha_hash, chunk.sha_hash);
        assert_eq!(back.guid, chunk.guid);
        let data = back.data().unwrap();
        assert_eq!(data, {
            let mut v = b"round trip data".to_vec(); // 15 bytes
            v.extend(std::iter::repeat_n(0u8, MAX_DATA - 15));
            v
        });
    }

    #[test]
    fn gcm_round_trip() {
        let key: [u8; 16] = *b"0123456789abcdef";
        let nonce: [u8; 12] = *b"0123456789ab";
        let plaintext = b"Hello AES-GCM";
        let km = expand_key(&key);
        let h = encrypt_block(&km, &[0u8; 16]);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(&nonce);
        j0[15] = 1;
        let s0 = encrypt_block(&km, &j0);
        let mut ctr = j0;
        let mut ciphertext = Vec::new();
        for chunk in plaintext.chunks(16) {
            ctr = inc32(&ctr);
            let ks = encrypt_block(&km, &ctr);
            for (i, &c) in chunk.iter().enumerate() {
                ciphertext.push(c ^ ks[i]);
            }
        }
        let x = ghash(&h, &[], &ciphertext);
        let mut tag = [0u8; 16];
        for i in 0..16 { tag[i] = s0[i] ^ x[i]; }
        let out = aes_gcm_decrypt(&key, &nonce, &ciphertext, &tag).unwrap();
        assert_eq!(out, plaintext);

        // Wrong tag must fail.
        let mut bad_tag = tag;
        bad_tag[0] ^= 0xFF;
        assert!(aes_gcm_decrypt(&key, &nonce, &ciphertext, &bad_tag).is_err());
    }

    #[test]
    fn zlib_round_trip() {
        let input = b"some compressible data some compressible data";
        let compressed = zlib_compress(input).unwrap();
        let decompressed = zlib_decompress(&compressed).unwrap();
        assert_eq!(decompressed, input);
    }
}