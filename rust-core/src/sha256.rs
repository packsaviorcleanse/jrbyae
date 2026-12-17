//! Pure-`std` FIPS 180-4 SHA-256 implementation and cryptographic `immutable_floors.mjs` integrity gate.

use std::fs;
use std::path::Path;

use crate::json::parse_json;
use crate::types::EXPECTED_FLOORS_SHA256;

const INITIAL_STATE: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[inline]
fn compress_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        let base = i * 4;
        w[i] = u32::from_be_bytes([
            block[base],
            block[base + 1],
            block[base + 2],
            block[base + 3],
        ]);
    }
    for i in 16..64 {
        let v15 = w[i - 15];
        let s0 = v15.rotate_right(7) ^ v15.rotate_right(18) ^ (v15 >> 3);
        let v2 = w[i - 2];
        let s1 = v2.rotate_right(17) ^ v2.rotate_right(19) ^ (v2 >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];

    for i in 0..64 {
        let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(big_s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = big_s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the exact 32-byte FIPS 180-4 SHA-256 digest with zero heap allocations.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut state = INITIAL_STATE;
    let bit_len = (data.len() as u64).wrapping_mul(8);

    let chunks = data.chunks_exact(64);
    let rem = chunks.remainder();
    for chunk in chunks {
        let mut block = [0u8; 64];
        block.copy_from_slice(chunk);
        compress_block(&mut state, &block);
    }

    let mut tail = [0u8; 64];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;

    if rem.len() < 56 {
        tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
        compress_block(&mut state, &tail);
    } else {
        compress_block(&mut state, &tail);
        let mut tail2 = [0u8; 64];
        tail2[56..64].copy_from_slice(&bit_len.to_be_bytes());
        compress_block(&mut state, &tail2);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Computes the 64-character lowercase hexadecimal FIPS 180-4 SHA-256 digest.
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(data);
    let mut out = String::with_capacity(64);
    for &byte in &digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Verifies `scripts/immutable_floors.mjs` against `EXPECTED_FLOORS_SHA256` and, when provided,
/// against `floorsSha256` inside `state/governance.json`.
pub fn verify_immutable_floors(
    floors_path: &Path,
    governance_path: Option<&Path>,
) -> Result<String, String> {
    let floors_bytes = fs::read(floors_path).map_err(|e| {
        format!(
            "FLOORS_READ_FAILED: cannot read '{}': {}",
            floors_path.display(),
            e
        )
    })?;
    let actual_hex = sha256_hex(&floors_bytes);

    if actual_hex != EXPECTED_FLOORS_SHA256 {
        return Err(format!(
            "FLOORS_HASH_MISMATCH: '{}' SHA-256 {} != pinned {}",
            floors_path.display(),
            actual_hex,
            EXPECTED_FLOORS_SHA256
        ));
    }

    if let Some(gov_path) = governance_path {
        let gov_raw = fs::read_to_string(gov_path).map_err(|e| {
            format!(
                "FLOORS_MANIFEST_MISSING: cannot read '{}': {}",
                gov_path.display(),
                e
            )
        })?;
        let gov_val = parse_json(&gov_raw).map_err(|e| {
            format!(
                "FLOORS_MANIFEST_INVALID: invalid JSON in '{}': {}",
                gov_path.display(),
                e
            )
        })?;
        let manifest_sha = gov_val.get_str("floorsSha256").ok_or_else(|| {
            format!(
                "FLOORS_MANIFEST_INVALID: missing string 'floorsSha256' in '{}'",
                gov_path.display()
            )
        })?;
        if manifest_sha.len() != 64 || !manifest_sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "FLOORS_MANIFEST_INVALID: 'floorsSha256' in '{}' is not 64 hex digits",
                gov_path.display()
            ));
        }
        let manifest_lower = manifest_sha.to_ascii_lowercase();
        if manifest_lower != actual_hex {
            return Err(format!(
                "FLOORS_HASH_MISMATCH: floors SHA-256 {} != governance floorsSha256 {}",
                actual_hex, manifest_lower
            ));
        }
    }

    Ok(actual_hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_fips_180_4_vectors() {
        // Empty string
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // "abc"
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56-byte boundary (two-block padding boundary)
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 64-byte exact block boundary
        let sixty_four = [b'a'; 64];
        assert_eq!(
            sha256_hex(&sixty_four),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
    }

    #[test]
    fn test_verify_real_immutable_floors_and_governance() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .to_path_buf();
        let floors = root.join("scripts/immutable_floors.mjs");
        let gov = root.join("state/governance.json");
        if floors.exists() && gov.exists() {
            let digest = verify_immutable_floors(&floors, Some(&gov)).expect("real floors must verify");
            assert_eq!(digest, EXPECTED_FLOORS_SHA256);
            let digest_no_gov = verify_immutable_floors(&floors, None).expect("pin-only verify must pass");
            assert_eq!(digest_no_gov, EXPECTED_FLOORS_SHA256);
        }
    }
}
