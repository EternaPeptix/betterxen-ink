//! Independent smoke/conformance checks for the vendored decoder.
//!
//! This test is not from macbox-gdk. It pins the bundled table blob's
//! 77,982-byte size and SHA-256, verifies `Tables::builtin()` parses it, and
//! feeds one hand-built 16-byte stream to every BC number `decode` accepts.
//! The stream is deliberately tiny: it is a scheduling/error-path probe, not
//! an encoder output. Each call must return `Ok` or `Err` without panicking.
//!
//! This does **not** validate a real BCPack stream, prove byte-exact texture
//! output, or establish agreement with Microsoft's `BCPack.dll`. No real
//! BCPack stream is available in this repository. The Windows-only upstream
//! reference comparison is the follow-up's first job.

use std::panic::{AssertUnwindSafe, catch_unwind};

use bx_bcpack::{TABLES_SIZE, Tables, decode};

const TABLES_SHA256: [u8; 32] = [
    0x1f, 0x1d, 0x47, 0x60, 0x41, 0x92, 0x02, 0xbb, 0x56, 0x72, 0xf0, 0xc4, 0x28, 0xce, 0x51, 0xe4,
    0x56, 0xb5, 0xd0, 0x8f, 0xba, 0xec, 0x8f, 0x37, 0x1d, 0x04, 0x3f, 0xd9, 0x4e, 0x01, 0xc3, 0x6b,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    let mut h = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (state, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *state = state.wrapping_add(value);
        }
    }
    let mut out = [0u8; 32];
    for (word, bytes) in h.iter().zip(out.as_chunks_mut::<4>().0) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[test]
fn builtin_tables_and_hand_built_streams_never_panic() {
    let blob = include_bytes!("../src/bcpack-tables.bin");
    assert_eq!(blob.len(), TABLES_SIZE);
    assert_eq!(sha256(blob), TABLES_SHA256);
    let tables = Tables::builtin().expect("bundled BCPack tables must parse");

    // One byte per lane in the first schedule round, then eight zero bytes.
    // Headers select model 0 with a one-byte payload. Whether that is enough
    // to finish a block depends on the format; both outcomes are permitted.
    let src = [0u8; 16];
    for bc in [1, 3, 4, 5, 6, 7] {
        let block_size = if bc == 1 || bc == 4 { 8 } else { 16 };
        let mut dst = vec![0u8; block_size];
        let result = catch_unwind(AssertUnwindSafe(|| decode(bc, &src, &mut dst, &tables)));
        let result = result.unwrap_or_else(|_| panic!("BC{bc} panicked"));
        if let Err(error) = result {
            assert!(!error.0.is_empty(), "BC{bc} returned an empty error");
        }
    }
}
