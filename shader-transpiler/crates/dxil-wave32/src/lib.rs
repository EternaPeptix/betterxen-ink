//! Lower `[WaveSize(64)]` DXIL pipelines to 32 lanes (M3-D2).
//!
//! D3DMetal creates `[WaveSize(64)]` pipelines but never runs them
//! (`docs/research/d3dmetal-gpu-limits.md`). The shader gate refuses them
//! with `E_NOTIMPL` (`shims/d3d12_xs/shader_gate.cpp`). This crate lowers a
//! **documented subset** of such kernels to 32 lanes.
//!
//! ## The subset we lower
//!
//! **Subset S0: a kernel that uses no wave operations.** For these, the only
//! change required is the `PSV0` chunk's `WaveLanesMin`/`WaveLanesMax`
//! fields (64/64 → 32/32). The DXIL bitcode is byte-identical.
//!
//! ## What we refuse
//!
//! A kernel that uses **any** wave operation (`dx.op.wave*`,
//! `WaveGetLaneIndex`, `WaveReadLaneAt`, `WaveActiveSum`, etc.) is **not**
//! lowered: reductions, lane indices, 64-bit lane masks, cross-half permutes
//! and group barriers all change meaning, and a transform that is wrong for
//! some kernels and right for others must say which it handles. We report
//! `Unsupported` with the list of wave operations found.
//!
//! ## Evidence
//!
//! The lowering is **structural only**: it rewrites the `PSV0` chunk and
//! detects wave operations in the bitcode's string table. Running the
//! lowered pipeline requires CrossOver + D3DMetal, which is not on this
//! host. No runtime GPU claim is made.
//!
//! ## The container digest is left stale
//!
//! A `DXBC` container carries a 16-byte digest at bytes 4..20. This crate
//! does not recompute it after rewriting `PSV0`, because nothing in the tree
//! establishes what the digest covers: `dxbc-accc` reads it but never
//! verifies it, and `shims/d3d12_xs/proxy.cpp` only bounds-checks the header
//! around it. A receiver that validates the digest against the chunk bytes
//! would reject a lowered container. Recomputing it needs a recorded answer
//! to "what does this digest cover", not a guess.
//!
//! `a_lowering_leaves_the_container_digest_untouched` pins that behaviour so
//! the limitation cannot be forgotten or accidentally mistaken for a fix.

use std::fmt;

/// Result of attempting to lower a `[WaveSize(64)]` DXBC container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lowered {
    /// The container was lowered: `PSV0` wave lanes are now 32/32.
    /// The DXIL bitcode is unchanged (subset S0).
    Lowered(Vec<u8>),
    /// The container was already 32-lane (or narrower); returned unchanged.
    Already32(Vec<u8>),
    /// The container uses wave operations and cannot be lowered by S0.
    /// Contains the list of wave operation names found in the bitcode.
    Unsupported(Vec<String>),
    /// The container has no `PSV0` chunk, or the chunk is too small to
    ///  contain wave-lane fields. This is a structural error, not a
    ///  lowering decision.
    NoPsv0,
}

impl fmt::Display for Lowered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lowered::Lowered(_) => write!(f, "lowered to 32 lanes (subset S0)"),
            Lowered::Already32(_) => write!(f, "already 32 lanes"),
            Lowered::Unsupported(ops) => {
                write!(
                    f,
                    "unsupported: wave operations present: {}",
                    ops.join(", ")
                )
            }
            Lowered::NoPsv0 => write!(f, "no PSV0 chunk or chunk too small"),
        }
    }
}

/// A DXBC chunk header: 4-byte FourCC + 4-byte size.
const CHUNK_HEADER_SIZE: usize = 8;

/// `PSV0` chunk FourCC.
const PSV0_FOURCC: &[u8; 4] = b"PSV0";

/// `DXIL` chunk FourCC.
const DXIL_FOURCC: &[u8; 4] = b"DXIL";

/// Offset of `WaveLanesMin` within `PSVRuntimeInfo1`'s stage-specific
/// runtime info, as used by `shims/d3d12_xs/shader_gate.cpp`:
/// `read_u32(psv0 + 4 + 16)`.
///
/// `PSV0` starts with a `uint32` `PSVRuntimeInfo` size, then
/// `PSVRuntimeInfo0`, whose 16-byte stage-specific area is followed by
/// `WaveLanesMin`/`WaveLanesMax` (two `uint32`s).
const WAVE_LANES_MIN_OFFSET: usize = 4 + 16;
const WAVE_LANES_MAX_OFFSET: usize = 4 + 16 + 4;

/// Minimum `PSV0` chunk size that contains both wave-lane fields.
const MIN_PSV0_SIZE: usize = WAVE_LANES_MAX_OFFSET + 4;

/// Read a little-endian `u32` from `bytes` at `offset`.
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Write a little-endian `u32` into `bytes` at `offset`.
fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// A parsed DXBC chunk: FourCC + payload.
struct Chunk<'a> {
    fourcc: &'a [u8; 4],
    payload: &'a [u8],
    /// Byte offset of the chunk header within the container.
    header_offset: usize,
}

/// Resolve the naked LLVM bitcode inside a `DXIL` chunk payload.
///
/// A shipped container's `DXIL` chunk holds a `DxilProgramHeader`, not bare
/// bitcode: `[0..4]` program version, `[4..8]` program size in dwords,
/// `[8..12]` the `DXIL` magic, `[16..20]` `BitcodeOffset` (relative to the
/// magic at payload byte 8) and `[20..24]` `BitcodeSize`. Passing the whole
/// payload to the bitstream reader would fail with `BadMagic`. A payload that
/// already begins with the `BC` magic is accepted as-is, which is what the
/// unit fixtures use.
fn naked_bitcode(payload: &[u8]) -> Option<&[u8]> {
    const BC_MAGIC: &[u8; 4] = b"BC\xc0\xde";
    if payload.len() >= 4 && &payload[0..4] == BC_MAGIC {
        return Some(payload);
    }
    if payload.len() < 24 || &payload[8..12] != b"DXIL" {
        return None;
    }
    let offset = read_u32(payload, 16)? as usize;
    let size = read_u32(payload, 20)? as usize;
    let start = 8usize.checked_add(offset)?;
    let end = start.checked_add(size)?;
    payload.get(start..end)
}

/// Walk the DXBC chunk table.
///
/// The container starts with `DXBC` magic, a 16-byte hash, a 4-byte
/// version, a 4-byte container size, a 4-byte chunk count, then a table
/// of `count` 4-byte offsets. Each offset points to a chunk header
/// (FourCC + size + payload).
fn parse_chunks(bytes: &[u8]) -> Option<Vec<Chunk<'_>>> {
    if bytes.len() < 32 || &bytes[0..4] != b"DXBC" {
        return None;
    }
    let chunk_count = read_u32(bytes, 28)? as usize;
    let table_end = 32 + chunk_count * 4;
    if table_end > bytes.len() {
        return None;
    }
    let mut chunks = Vec::with_capacity(chunk_count);
    for index in 0..chunk_count {
        let offset = read_u32(bytes, 32 + index * 4)? as usize;
        if offset < table_end || offset + CHUNK_HEADER_SIZE > bytes.len() {
            return None;
        }
        let fourcc: &[u8; 4] = bytes[offset..offset + 4].try_into().ok()?;
        let size = read_u32(bytes, offset + 4)? as usize;
        let payload_start = offset + CHUNK_HEADER_SIZE;
        if payload_start + size > bytes.len() {
            return None;
        }
        chunks.push(Chunk {
            fourcc,
            payload: &bytes[payload_start..payload_start + size],
            header_offset: offset,
        });
    }
    Some(chunks)
}

/// Find a chunk by FourCC.
fn find_chunk<'a>(chunks: &'a [Chunk<'a>], fourcc: &[u8; 4]) -> Option<&'a Chunk<'a>> {
    chunks.iter().find(|c| c.fourcc == fourcc)
}

/// Scan the DXIL bitcode for wave-operation names.
///
/// Wave operations are taken from `dxil_bitcode`'s resolved `wave_ops`, not
/// from an ASCII scan of the bitcode. A compiled module need not keep its
/// intrinsic names as plain bytes: `dxc_wave64_lanes.bc` uses
/// `WaveGetLaneCount` / `WaveGetLaneIndex` / `WaveReadLaneFirst` and contains
/// none of those strings, so a substring scan reported "no wave operations".
/// (The function's own body comment below records the same trap.)
///
/// This is a **conservative** scan: any match means we refuse to lower.
/// A false positive (e.g. a comment containing "wave") is safe — it only
/// means we report `Unsupported` rather than lowering.
fn find_wave_operations(bitcode: &[u8]) -> Vec<String> {
    // Use the bitstream reader's resolved declaration names, not a byte-string
    // scan. A compiled module does not have to keep its intrinsic names as
    // plain ASCII: `dxc_wave64_lanes.bc` uses WaveGetLaneCount,
    // WaveGetLaneIndex and WaveReadLaneFirst, yet contains none of those
    // strings as bytes. Scanning for them there would report "no wave
    // operations" and lower a kernel whose semantics depend on the wave width.
    //
    // This is the structurally safe direction: anything the reader cannot
    // resolve is treated as a wave operation, so an uncertain module is
    // refused rather than silently lowered.
    match naked_bitcode(bitcode)
        .and_then(|bc| dxbc_accc::dxil_bitcode::inspect_bitcode_report(bc).ok())
    {
        Some(report) => {
            let mut ops = report.wave_ops;
            ops.sort();
            ops.dedup();
            ops
        }
        None => vec!["unresolved bitcode".to_string()],
    }
}

/// Lower a `[WaveSize(64)]` DXBC container to 32 lanes.
///
/// See the module documentation for the subset definition.
pub fn lower_wave64_to_32(bytes: &[u8]) -> Lowered {
    let chunks = match parse_chunks(bytes) {
        Some(c) => c,
        None => return Lowered::NoPsv0,
    };

    let psv0 = match find_chunk(&chunks, PSV0_FOURCC) {
        Some(c) => c,
        None => return Lowered::NoPsv0,
    };

    if psv0.payload.len() < MIN_PSV0_SIZE {
        return Lowered::NoPsv0;
    }

    let lanes_min = match read_u32(psv0.payload, WAVE_LANES_MIN_OFFSET) {
        Some(v) => v,
        None => return Lowered::NoPsv0,
    };
    let lanes_max = match read_u32(psv0.payload, WAVE_LANES_MAX_OFFSET) {
        Some(v) => v,
        None => return Lowered::NoPsv0,
    };

    if lanes_min <= 32 && lanes_max <= 32 {
        return Lowered::Already32(bytes.to_vec());
    }

    // The kernel needs lowering. Check for wave operations in the DXIL
    // bitcode.
    let dxil = match find_chunk(&chunks, DXIL_FOURCC) {
        Some(c) => c,
        None => return Lowered::NoPsv0,
    };

    let wave_ops = find_wave_operations(dxil.payload);
    if !wave_ops.is_empty() {
        return Lowered::Unsupported(wave_ops);
    }

    // Subset S0: no wave operations. Rewrite PSV0 wave lanes to 32/32.
    let mut lowered = bytes.to_vec();
    let psv0_payload_start = psv0.header_offset + CHUNK_HEADER_SIZE;
    write_u32(&mut lowered, psv0_payload_start + WAVE_LANES_MIN_OFFSET, 32);
    write_u32(&mut lowered, psv0_payload_start + WAVE_LANES_MAX_OFFSET, 32);
    Lowered::Lowered(lowered)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read a committed LLVM bitcode fixture.
    fn fixture(name: &str) -> Vec<u8> {
        let path = format!(
            "{}/../dxbc-accc/tests/fixtures/{name}.bc",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
    }

    /// Build a minimal DXBC container with a `PSV0` chunk and a `DXIL` chunk.
    ///
    /// Layout: DXBC magic + 16-byte hash + version + container_size +
    /// chunk_count + offset_table[2] + PSV0 chunk + DXIL chunk.
    fn build_dxbc(psv0_lanes_min: u32, psv0_lanes_max: u32, dxil_payload: &[u8]) -> Vec<u8> {
        let psv0_size = MIN_PSV0_SIZE;
        let dxil_size = dxil_payload.len();
        let chunk_count = 2u32;
        let table_end = 32 + (chunk_count as usize) * 4;
        let psv0_offset = table_end;
        let dxil_offset = psv0_offset + CHUNK_HEADER_SIZE + psv0_size;
        let total_size = dxil_offset + CHUNK_HEADER_SIZE + dxil_size;

        let mut bytes = Vec::with_capacity(total_size);
        // DXBC magic
        bytes.extend_from_slice(b"DXBC");
        // 16-byte hash (zeros)
        bytes.extend_from_slice(&[0u8; 16]);
        // version
        bytes.extend_from_slice(&1u32.to_le_bytes());
        // container size
        bytes.extend_from_slice(&(total_size as u32).to_le_bytes());
        // chunk count
        bytes.extend_from_slice(&chunk_count.to_le_bytes());
        // offset table
        bytes.extend_from_slice(&(psv0_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&(dxil_offset as u32).to_le_bytes());

        // PSV0 chunk
        bytes.extend_from_slice(PSV0_FOURCC);
        bytes.extend_from_slice(&(psv0_size as u32).to_le_bytes());
        let mut psv0 = vec![0u8; psv0_size];
        write_u32(&mut psv0, WAVE_LANES_MIN_OFFSET, psv0_lanes_min);
        write_u32(&mut psv0, WAVE_LANES_MAX_OFFSET, psv0_lanes_max);
        bytes.extend_from_slice(&psv0);

        // DXIL chunk
        bytes.extend_from_slice(DXIL_FOURCC);
        bytes.extend_from_slice(&(dxil_size as u32).to_le_bytes());
        bytes.extend_from_slice(dxil_payload);

        bytes
    }

    #[test]
    fn lowers_wave64_without_wave_ops() {
        // `none.bc` is a real clang-emitted module with no wave intrinsics.
        // A four-byte magic is not enough: the reader parses the string table,
        // so the fixture has to be a complete module.
        let dxil = fixture("none");
        let bytes = build_dxbc(64, 64, &dxil);
        match lower_wave64_to_32(&bytes) {
            Lowered::Lowered(lowered) => {
                let chunks = parse_chunks(&lowered).unwrap();
                let psv0 = find_chunk(&chunks, PSV0_FOURCC).unwrap();
                assert_eq!(read_u32(psv0.payload, WAVE_LANES_MIN_OFFSET), Some(32));
                assert_eq!(read_u32(psv0.payload, WAVE_LANES_MAX_OFFSET), Some(32));
            }
            other => panic!("expected Lowered, got {other}"),
        }
    }

    #[test]
    fn already_32_lanes() {
        let dxil = fixture("none");
        let bytes = build_dxbc(32, 32, &dxil);
        match lower_wave64_to_32(&bytes) {
            Lowered::Already32(b) => assert_eq!(b, bytes),
            other => panic!("expected Already32, got {other}"),
        }
    }

    #[test]
    fn refuses_wave_ops() {
        // `dxc_wave64_lanes.bc` uses WaveGetLaneCount / WaveGetLaneIndex /
        // WaveReadLaneFirst, yet holds none of those names as plain bytes. It
        // is the regression vector for the old ASCII scan: that scan reported
        // no wave operations here and would have lowered a wave-dependent
        // kernel.
        let dxil = fixture("dxc_wave64_lanes");
        let bytes = build_dxbc(64, 64, &dxil);
        match lower_wave64_to_32(&bytes) {
            Lowered::Unsupported(ops) => {
                // The reader keeps the declaration's own spelling.
                let joined = ops.join(" ").to_lowercase();
                assert!(joined.contains("wavegetlaneindex"), "{ops:?}");
            }
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn a_lowering_leaves_the_container_digest_untouched() {
        // The DXBC header's 16-byte digest (bytes 4..20) is not recomputed
        // after the PSV0 rewrite. Pin that, so the limitation in the module
        // docs stays true and a future fix has to update this test.
        let dxil = fixture("none");
        let bytes = build_dxbc(64, 64, &dxil);
        let digest_before = &bytes[4..20];
        match lower_wave64_to_32(&bytes) {
            Lowered::Lowered(lowered) => {
                assert_eq!(
                    &lowered[4..20],
                    digest_before,
                    "digest left stale, not rewritten"
                );
                // The PSV0 lane fields really did change, so this is a stale
                // digest over changed bytes rather than a no-op lowering.
                let psv0_offset = 32 + 2 * 4;
                let payload_start = psv0_offset + 8;
                assert_eq!(
                    read_u32(&lowered, payload_start + WAVE_LANES_MIN_OFFSET),
                    Some(32)
                );
            }
            other => panic!("expected Lowered, got {other}"),
        }
    }

    #[test]
    fn truncated_container() {
        let bytes = b"DXBC";
        assert_eq!(lower_wave64_to_32(bytes), Lowered::NoPsv0);
    }

    #[test]
    fn missing_psv0() {
        let dxil = b"BC\xc0\xde\x00\x00\x00\x00";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes()); // 1 chunk
        bytes.extend_from_slice(DXIL_FOURCC);
        bytes.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        bytes.extend_from_slice(dxil);
        assert_eq!(lower_wave64_to_32(&bytes), Lowered::NoPsv0);
    }

    #[test]
    fn psv0_too_small() {
        let dxil = b"BC\xc0\xde\x00\x00\x00\x00";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&2u32.to_le_bytes()); // 2 chunks
        // PSV0 with size 4 (too small)
        bytes.extend_from_slice(PSV0_FOURCC);
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 4]);
        // DXIL
        bytes.extend_from_slice(DXIL_FOURCC);
        bytes.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        bytes.extend_from_slice(dxil);
        assert_eq!(lower_wave64_to_32(&bytes), Lowered::NoPsv0);
    }
}
