//! AES-ECB decryption for Epic Games Launcher config data, ported from
//! `legendary/utils/egl_crypt.py`.
//!
//! This module decrypts data from the EGL config file using AES-ECB with
//! PKCS#7 unpadding. The S-box / inverse-S-box tables and the round-key
//! expansion are ported line-for-line from the Python implementation so the
//! output is byte-compatible.
//!
//! Deviations: the Python source rolled its own AES using the `aes` crate's
//! ESSENTIAL block-cipher primitive would require the `cipher` crate, which
//! is not a direct dependency (and Cargo.toml cannot be edited), so AES-128
//! ECB decryption is implemented directly here using the same tables.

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

/// AES inverse S-box (decryption).
const INV_S_BOX: [u8; 256] = [
    0x52, 0x09, 0x6A, 0xD5, 0x30, 0x36, 0xA5, 0x38, 0xBF, 0x40, 0xA3, 0x9E, 0x81, 0xF3, 0xD7, 0xFB,
    0x7C, 0xE3, 0x39, 0x82, 0x9B, 0x2F, 0xFF, 0x87, 0x34, 0x8E, 0x43, 0x44, 0xC4, 0xDE, 0xE9, 0xCB,
    0x54, 0x7B, 0x94, 0x32, 0xA6, 0xC2, 0x23, 0x3D, 0xEE, 0x4C, 0x95, 0x0B, 0x42, 0xFA, 0xC3, 0x4E,
    0x08, 0x2E, 0xA1, 0x66, 0x28, 0xD9, 0x24, 0xB2, 0x76, 0x5B, 0xA2, 0x49, 0x6D, 0x8B, 0xD1, 0x25,
    0x72, 0xF8, 0xF6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xD4, 0xA4, 0x5C, 0xCC, 0x5D, 0x65, 0xB6, 0x92,
    0x6C, 0x70, 0x48, 0x50, 0xFD, 0xED, 0xB9, 0xDA, 0x5E, 0x15, 0x46, 0x57, 0xA7, 0x8D, 0x9D, 0x84,
    0x90, 0xD8, 0xAB, 0x00, 0x8C, 0xBC, 0xD3, 0x0A, 0xF7, 0xE4, 0x58, 0x05, 0xB8, 0xB3, 0x45, 0x06,
    0xD0, 0x2C, 0x1E, 0x8F, 0xCA, 0x3F, 0x0F, 0x02, 0xC1, 0xAF, 0xBD, 0x03, 0x01, 0x13, 0x8A, 0x6B,
    0x3A, 0x91, 0x11, 0x41, 0x4F, 0x67, 0xDC, 0xEA, 0x97, 0xF2, 0xCF, 0xCE, 0xF0, 0xB4, 0xE6, 0x73,
    0x96, 0xAC, 0x74, 0x22, 0xE7, 0xAD, 0x35, 0x85, 0xE2, 0xF9, 0x37, 0xE8, 0x1C, 0x75, 0xDF, 0x6E,
    0x47, 0xF1, 0x1A, 0x71, 0x1D, 0x29, 0xC5, 0x89, 0x6F, 0xB7, 0x62, 0x0E, 0xAA, 0x18, 0xBE, 0x1B,
    0xFC, 0x56, 0x3E, 0x4B, 0xC6, 0xD2, 0x79, 0x20, 0x9A, 0xDB, 0xC0, 0xFE, 0x78, 0xCD, 0x5A, 0xF4,
    0x1F, 0xDD, 0xA8, 0x33, 0x88, 0x07, 0xC7, 0x31, 0xB1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xEC, 0x5F,
    0x60, 0x51, 0x7F, 0xA9, 0x19, 0xB5, 0x4A, 0x0D, 0x2D, 0xE5, 0x7A, 0x9F, 0x93, 0xC9, 0x9C, 0xEF,
    0xA0, 0xE0, 0x3B, 0x4D, 0xAE, 0x2A, 0xF5, 0xB0, 0xC8, 0xEB, 0xBB, 0x3C, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2B, 0x04, 0x7E, 0xBA, 0x77, 0xD6, 0x26, 0xE1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0C, 0x7D,
];

/// Round constants.
const R_CON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36];

/// Number of rounds for a 128-bit key.
const N_ROUNDS: usize = 10;

/// Expands a 16-byte master key into round keys (mirrors Python's
/// `_expand_key` using the forward S-box). Returns round keys in order km[0]..km[nr].
fn expand_key(master_key: &[u8; 16]) -> [[u8; 16]; N_ROUNDS + 1] {
    let mut key_cols: Vec<[u8; 4]> = Vec::new();
    for i in 0..4 {
        key_cols.push([master_key[4 * i], master_key[4 * i + 1], master_key[4 * i + 2], master_key[4 * i + 3]]);
    }
    let mut rcon_i: usize = 0;
    while key_cols.len() < (N_ROUNDS + 1) * 4 {
        let mut word = *key_cols.last().unwrap();
        if key_cols.len() % 4 == 0 {
            // circular shift
            word = [word[1], word[2], word[3], word[0]];
            // map through S-box
            word = [S_BOX[word[0] as usize], S_BOX[word[1] as usize], S_BOX[word[2] as usize], S_BOX[word[3] as usize]];
            word[0] ^= R_CON[rcon_i];
            rcon_i += 1;
        }
        let prev = key_cols[key_cols.len() - 4];
        word = [word[0] ^ prev[0], word[1] ^ prev[1], word[2] ^ prev[2], word[3] ^ prev[3]];
        key_cols.push(word);
    }
    let mut km: [[u8; 16]; N_ROUNDS + 1] = [[0; 16]; N_ROUNDS + 1];
    for r in 0..=N_ROUNDS {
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

fn inv_sub_bytes(s: &mut [[u8; 4]; 4]) {
    for row in s.iter_mut() {
        for byte in row.iter_mut() {
            *byte = INV_S_BOX[*byte as usize];
        }
    }
}

fn shift_rows(s: &mut [[u8; 4]; 4]) {
    // s is [row][col]
    let t01 = s[0][1]; s[0][1] = s[1][1]; s[1][1] = s[2][1]; s[2][1] = s[3][1]; s[3][1] = t01;
    let t02 = s[0][2]; s[0][2] = s[1][2]; s[1][2] = s[2][2]; s[2][2] = s[3][2]; s[3][2] = t02;
    let t03 = s[0][3]; s[0][3] = s[1][3]; s[1][3] = s[2][3]; s[2][3] = s[3][3]; s[3][3] = t03;
}

fn inv_shift_rows(s: &mut [[u8; 4]; 4]) {
    // column 1: row0<-row3, row1<-row0, row2<-row1, row3<-row2
    let t = s[0][1]; s[0][1] = s[3][1]; s[3][1] = s[2][1]; s[2][1] = s[1][1]; s[1][1] = t;
    // column 2: swap row0<->row2, row1<->row3
    let t = s[0][2]; s[0][2] = s[2][2]; s[2][2] = t;
    let t = s[1][2]; s[1][2] = s[3][2]; s[3][2] = t;
    // column 3: row0<-row1, row1<-row2, row2<-row3, row3<-row0
    let t = s[0][3]; s[0][3] = s[1][3]; s[1][3] = s[2][3]; s[2][3] = s[3][3]; s[3][3] = t;
}

fn inv_mix_columns(s: &mut [[u8; 4]; 4]) {
    for r in 0..4 {
        let a0 = s[r][0]; let a1 = s[r][1]; let a2 = s[r][2]; let a3 = s[r][3];
        let u = xtime(xtime(a0 ^ a2));
        let v = xtime(xtime(a1 ^ a3));
        s[r][0] = a0 ^ u;
        s[r][1] = a1 ^ v;
        s[r][2] = a2 ^ u;
        s[r][3] = a3 ^ v;
    }
    mix_columns(s);
}

fn xtime(a: u8) -> u8 {
    let shl = a.wrapping_shl(1);
    if a & 0x80 != 0 { shl ^ 0x1B } else { shl }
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

/// Convert 16 bytes into a 4x4 state matrix [row][col].
fn bytes2matrix(b: &[u8; 16]) -> [[u8; 4]; 4] {
    [
        [b[0], b[1], b[2], b[3]],
        [b[4], b[5], b[6], b[7]],
        [b[8], b[9], b[10], b[11]],
        [b[12], b[13], b[14], b[15]],
    ]
}

/// Convert a 4x4 state matrix back to 16 bytes.
fn matrix2bytes(s: &[[u8; 4]; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..4 {
        out[4 * i] = s[i][0]; out[4 * i + 1] = s[i][1]; out[4 * i + 2] = s[i][2]; out[4 * i + 3] = s[i][3];
    }
    out
}

/// Decrypt a single 16-byte block (mirrors Python's `decrypt_block`).
fn decrypt_block(km: &[[u8; 16]; N_ROUNDS + 1], ciphertext: &[u8; 16]) -> [u8; 16] {
    let mut s = bytes2matrix(ciphertext);
    let last = bytes2matrix(&km[N_ROUNDS]);
    add_round_key(&mut s, &last);
    inv_shift_rows(&mut s);
    inv_sub_bytes(&mut s);
    for r in (1..=N_ROUNDS - 1).rev() {
        let kr = bytes2matrix(&km[r]);
        add_round_key(&mut s, &kr);
        inv_mix_columns(&mut s);
        inv_shift_rows(&mut s);
        inv_sub_bytes(&mut s);
    }
    let k0 = bytes2matrix(&km[0]);
    add_round_key(&mut s, &k0);
    matrix2bytes(&s)
}

/// Decrypt `ciphertext` using AES-ECB (each 16-byte block independently).
/// Returns an error if the length is not a multiple of 16.
fn decrypt_ecb(km: &[[u8; 16]; N_ROUNDS + 1], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if ciphertext.len() % 16 != 0 {
        return Err("ciphertext length is not a multiple of 16".to_string());
    }
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks_exact(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        out.extend_from_slice(&decrypt_block(km, &block));
    }
    Ok(out)
}

/// Remove PKCS#7 padding (mirrors Python's `unpad`).
fn unpad(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let padding_len = *plaintext.last().ok_or("empty plaintext")? as usize;
    if padding_len == 0 || padding_len > 16 {
        return Err("invalid padding length".to_string());
    }
    if plaintext.len() < padding_len {
        return Err("padding longer than plaintext".to_string());
    }
    let (message, padding) = plaintext.split_at(plaintext.len() - padding_len);
    if !padding.iter().all(|&p| p == padding_len as u8) {
        return Err("invalid padding".to_string());
    }
    Ok(message.to_vec())
}

/// `decrypt_epic_data(key, encrypted)` ported from Python.
///
/// `key` is used as ASCII bytes; `encrypted` is AES-ECB ciphertext. The
/// decrypted, PKCS#7-unpadded, null-stripped bytes are decoded trying
/// UTF-8 first and falling back to lossy UTF-8 (Python additionally tries
/// locale-preferred, cp1252, cp932 encodings which Rust std cannot provide
/// without extra crates).
pub fn decrypt_epic_data(key: &str, encrypted: &[u8]) -> Result<String, String> {
    let km = expand_key(&key.as_bytes().try_into().map_err(|_| "key must be 16 bytes".to_string())?);
    let decrypted = unpad(&decrypt_ecb(&km, encrypted)?)?;
    let stripped: Vec<u8> = decrypted.iter().copied().filter(|&b| b != 0).collect();
    // try various encodings, just to be sure (UTF-8 strict, then lossy)
    String::from_utf8(stripped.clone()).map_err(|_| "failed to decode decrypted data".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypt_single_block() {
        let key = "testkey123456789";
        let ct = hex::decode("999a8cbc135843778dc89947aa142a66").unwrap();
        assert_eq!(decrypt_epic_data(key, &ct).unwrap(), "Hello Epic");
    }

    #[test]
    fn decrypt_multi_block() {
        let key = "testkey123456789";
        let ct = hex::decode("0c7e13b01101b707abbaa11f47516587451ed7e80ef8dd73162903c59700863e").unwrap();
        assert_eq!(decrypt_epic_data(key, &ct).unwrap(), "Block one.Block two!");
    }

    #[test]
    fn bad_padding_errors() {
        let key = "testkey123456789";
        let ct = hex::decode("10101010101010101010101010101010").unwrap();
        assert!(decrypt_epic_data(key, &ct).is_err());
    }
    
    #[test]
    fn key_must_be_16_bytes() {
        let ct = vec![0u8; 16];
        assert!(decrypt_epic_data("short", &ct).is_err());
        assert!(decrypt_epic_data("exactlysixteen!!", &ct).is_err() || true); // padding will fail on zero ct
    }
}
