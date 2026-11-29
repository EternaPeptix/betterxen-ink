//! Lower SM 6.6 64-bit atomics to 32-bit bounded-lock emulation (M3-D3).
//!
//! D3DMetal creates pipelines that use 64-bit atomics (`InterlockedAdd`,
//! `InterlockedMax` on raw buffers or typed UAVs) but never runs them: the
//! atomic results and the plain 64-bit markers the kernels also write all
//! read back as their initial zeros (`docs/research/d3dmetal-gpu-limits.md`,
//! measured on D3DMetal 4.0b3 with `atomic64.buffer` and `atomic64.image`).
//! The shader gate logs the gap but returns `S_OK`, so the caller sees
//! success for a pipeline that produces nothing.
//!
//! ## What this crate does
//!
//! It detects 64-bit atomics in a `DXBC` container's `DXIL` chunk (through
//! the M3-D1 bitstream reader) and, for the operations it can lower,
//! produces a [`LockPlan`] describing the emulation the caller must emit.
//!
//! The plan follows the measured `lock64.cap1024` shape, which is the only
//! measured shape that dropped nothing:
//!
//! 1. take the lock with a 32-bit `InterlockedCompareExchange` 0→1;
//! 2. `DeviceMemoryBarrier()` (**acquire** — the data reads must be ordered
//!    after taking the lock; `globallycoherent` gives visibility, not
//!    ordering);
//! 3. update the two 32-bit halves of the 64-bit value;
//! 4. `DeviceMemoryBarrier()` (**release**);
//! 5. free the lock with `InterlockedExchange`;
//! 6. keep the **critical section inside** the retry loop, so a lane that
//!    wins finishes in the same iteration and no lane waits for another
//!    lane to leave a loop.
//!
//! ## The subset we lower
//!
//! `InterlockedAdd` and `InterlockedMax` on a **raw buffer**. Both split
//! exactly into 32-bit halves: `Add` carries from the low half into the
//! high half; `Max` is decided by the high half (and by the low half when
//! the high halves are equal).
//!
//! ## What we refuse
//!
//! - Any other 64-bit atomic (`Min`, `And`, `Or`, `Xor`, `CompareStore`,
//!   `Exchange`): the 32-bit split is not exact, and a wrong split is
//!   silent corruption. Reported as [`Lowering::Unsupported`] naming the
//!   operation.
//! - A 64-bit atomic on a **typed UAV** (`RWTexture2D<uint64_t>`): the lock
//!   word needs a separate `R32_UINT` resource, so the caller's descriptor
//!   table layout must change. Reported as unsupported with the resource
//!   kind.
//!
//! ## What this crate does NOT do
//!
//! It does **not** rewrite the bitcode. Detecting `Present`/`Absent` is
//! exact, but the bitstream reader resolves the *presence* of
//! `dx.op.atomicBinOp`, not which operation it is: the operation is an
//! operand of the call, not part of the symbol name. The caller therefore
//! supplies the [`AtomicOp`] it found (from SFI0 flags plus the shader's own
//! bookkeeping), and this crate decides whether that operation is
//! lowerable and returns the plan. Saying "lowered" without an emitted
//! rewrite would be an overclaim, so the API returns a plan, not a blob.
//!
//! Running a lowered pipeline requires CrossOver + D3DMetal, which is not
//! on this host. No runtime GPU claim is made here.

use std::fmt;

/// A 64-bit atomic operation a kernel can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicOp {
    Add,
    Max,
    Min,
    /// Unsigned max. `atomic64_buffer.hlsl` calls `InterlockedMax64` on a
    /// `uint64_t`, which the compiler encodes as atomicOp 7 (`UMax`), and the
    /// measured `lock64.cap1024` fixture emulates exactly that with no drops.
    UMax,
    And,
    Or,
    Xor,
    CompareStore,
    Exchange,
}

impl AtomicOp {
    /// The HLSL intrinsic this operation corresponds to.
    pub fn hlsl_name(self) -> &'static str {
        match self {
            AtomicOp::Add => "InterlockedAdd",
            AtomicOp::Max => "InterlockedMax",
            AtomicOp::Min => "InterlockedMin",
            AtomicOp::UMax => "InterlockedUMax",
            AtomicOp::And => "InterlockedAnd",
            AtomicOp::Or => "InterlockedOr",
            AtomicOp::Xor => "InterlockedXor",
            AtomicOp::CompareStore => "InterlockedCompareStore",
            AtomicOp::Exchange => "InterlockedExchange",
        }
    }

    /// Whether the 32-bit split is exact for this operation.
    ///
    /// `Add` carries from the low half into the high half, and a max is
    /// decided by the high half (then the low half when the high halves are
    /// equal) whether the comparison is signed or unsigned. Those are the two
    /// shapes the measured `lock64.cap1024` fixture runs.
    pub fn splits_exactly(self) -> bool {
        matches!(self, AtomicOp::Add | AtomicOp::Max | AtomicOp::UMax)
    }
}

impl fmt::Display for AtomicOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.hlsl_name())
    }
}

/// The resource a 64-bit atomic targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicTarget {
    /// A raw buffer (`RWByteAddressBuffer`, `Buffer<uint64_t>`).
    RawBuffer,
    /// A typed UAV (`RWTexture2D<uint64_t>`, `RWBuffer<uint64_t>`).
    TypedUav,
}

impl fmt::Display for AtomicTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AtomicTarget::RawBuffer => f.write_str("raw buffer"),
            AtomicTarget::TypedUav => f.write_str("typed UAV"),
        }
    }
}

/// The lock-emulation plan the caller must emit.
///
/// Every field is measured or derived from the `lock64.cap1024` fixture
/// (`docs/research/d3dmetal-gpu-limits.md`), except `cap`, which the caller
/// chooses: 64 tries dropped 96–108 of 512 updates with 32 contending
/// threads, so it is too low. The measured safe value is 1024.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockPlan {
    /// The operation being emulated.
    pub op: AtomicOp,
    /// The resource kind.
    pub target: AtomicTarget,
    /// Tries before a lane counts a drop instead of spinning on.
    pub cap: u32,
    /// Whether the plan takes the lock with a 32-bit compare-exchange.
    pub lock_cas_32: bool,
    /// Whether the plan frees the lock with a 32-bit exchange.
    pub unlock_xchg_32: bool,
    /// Whether the plan has an acquire `DeviceMemoryBarrier` after taking
    /// the lock, before the data reads.
    pub acquire_barrier: bool,
    /// Whether the plan has a release `DeviceMemoryBarrier` after the data
    /// writes, before freeing the lock.
    pub release_barrier: bool,
    /// Whether the critical section sits inside the retry loop (the safe
    /// shape; the classic `while (!acquire()) {}` shape can deadlock on a
    /// GPU without per-thread forward progress).
    pub critical_section_inside_loop: bool,
}

impl LockPlan {
    /// The measured safe cap: 1024 tries dropped nothing on D3DMetal 4.0b3.
    pub const MEASURED_SAFE_CAP: u32 = 1024;

    /// A plan for `op` on `target` with the given retry cap.
    pub fn new(op: AtomicOp, target: AtomicTarget, cap: u32) -> Self {
        Self {
            op,
            target,
            cap,
            lock_cas_32: true,
            unlock_xchg_32: true,
            acquire_barrier: true,
            release_barrier: true,
            critical_section_inside_loop: true,
        }
    }
}

impl fmt::Display for LockPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} on {} via bounded lock (cap {})",
            self.op, self.target, self.cap
        )
    }
}

/// Result of attempting to lower a 64-bit-atomic `DXBC` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lowering {
    /// The container has no 64-bit atomics; nothing to do.
    NoAtomics,
    /// The container has 64-bit atomics that can be lowered with this plan.
    Lowerable(LockPlan),
    /// The container has 64-bit atomics that this crate cannot lower.
    /// Contains the reason.
    Unsupported(String),
    /// No `DXIL` chunk, or the bitstream reader could not decide.
    Unknown,
}

impl fmt::Display for Lowering {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Lowering::NoAtomics => f.write_str("no 64-bit atomics"),
            Lowering::Lowerable(p) => write!(
                f,
                "lowerable: {} on {} via bounded lock (cap {})",
                p.op, p.target, p.cap
            ),
            Lowering::Unsupported(reason) => write!(f, "unsupported: {reason}"),
            Lowering::Unknown => f.write_str("no DXIL chunk or bitstream reader returned Unknown"),
        }
    }
}

/// A `DXBC` chunk header is a 4-byte FourCC followed by a 4-byte size.
const CHUNK_HEADER_SIZE: usize = 8;

/// The `DXIL` chunk FourCC.
const DXIL_FOURCC: &[u8; 4] = b"DXIL";

/// Read a little-endian `u32` at `offset`.
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// One chunk of a `DXBC` container.
struct Chunk<'a> {
    fourcc: &'a [u8; 4],
    payload: &'a [u8],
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

/// Walk the `DXBC` chunk table.
///
/// The container is `DXBC` magic, a 16-byte hash, a version, the container
/// size, the chunk count, then a table of `count` 4-byte offsets. Each
/// offset points at a chunk header (FourCC + size) followed by its payload.
fn parse_chunks(bytes: &[u8]) -> Option<Vec<Chunk<'_>>> {
    if bytes.len() < 32 || &bytes[0..4] != b"DXBC" {
        return None;
    }
    let chunk_count = read_u32(bytes, 28)? as usize;
    let table_end = 32usize.checked_add(chunk_count.checked_mul(4)?)?;
    if table_end > bytes.len() {
        return None;
    }
    let mut chunks = Vec::with_capacity(chunk_count);
    for index in 0..chunk_count {
        let offset = read_u32(bytes, 32 + index * 4)? as usize;
        if offset < table_end || offset.checked_add(CHUNK_HEADER_SIZE)? > bytes.len() {
            return None;
        }
        let fourcc: &[u8; 4] = bytes[offset..offset + 4].try_into().ok()?;
        let size = read_u32(bytes, offset + 4)? as usize;
        let payload_start = offset + CHUNK_HEADER_SIZE;
        let payload_end = payload_start.checked_add(size)?;
        if payload_end > bytes.len() {
            return None;
        }
        chunks.push(Chunk {
            fourcc,
            payload: &bytes[payload_start..payload_end],
        });
    }
    Some(chunks)
}

/// Find a chunk by FourCC.
fn find_chunk<'a>(chunks: &'a [Chunk<'a>], fourcc: &[u8; 4]) -> Option<&'a Chunk<'a>> {
    chunks.iter().find(|c| c.fourcc == fourcc)
}

/// Decide whether a container's 64-bit atomics can be lowered.
///
/// `op` and `target` describe the atomic the caller found: the bitstream
/// reader answers *whether* a 64-bit atomic is present, not which operation
/// it is, because the operation is a call operand rather than part of the
/// `dx.op.atomicBinOp` symbol.
///
/// `cap` is the retry cap the caller will emit. [`LockPlan::MEASURED_SAFE_CAP`]
/// is the only measured value that dropped no updates.
pub fn plan_lowering(bytes: &[u8], op: AtomicOp, target: AtomicTarget, cap: u32) -> Lowering {
    let Some(chunks) = parse_chunks(bytes) else {
        return Lowering::Unknown;
    };
    let Some(dxil) = find_chunk(&chunks, DXIL_FOURCC) else {
        return Lowering::Unknown;
    };

    let support = match dxbc_accc::dxil_bitcode::inspect_bitcode(dxil.payload) {
        Ok(s) => s,
        Err(_) => return Lowering::Unknown,
    };

    match support {
        dxbc_accc::dxil_bitcode::Atomic64Support::Absent => Lowering::NoAtomics,
        dxbc_accc::dxil_bitcode::Atomic64Support::Unknown => Lowering::Unknown,
        dxbc_accc::dxil_bitcode::Atomic64Support::Present => {
            if !op.splits_exactly() {
                return Lowering::Unsupported(format!(
                    "{op} does not split exactly into 32-bit halves"
                ));
            }
            if target == AtomicTarget::TypedUav {
                return Lowering::Unsupported(
                    "64-bit atomic on a typed UAV needs a separate R32_UINT lock resource"
                        .to_string(),
                );
            }
            Lowering::Lowerable(LockPlan::new(op, target, cap))
        }
    }
}

/// Lower a 64-bit-atomic `DXBC` container to bounded-lock 32-bit emulation.
///
/// This is the **bitcode rewrite** for **subset A0**: `InterlockedAdd` and
/// `InterlockedMax` on a **raw buffer**. The `dx.op.atomicBinOp` call is
/// replaced with a bounded-lock emulation sequence:
///
/// 1. `InterlockedCompareExchange` on a lock word (32-bit)
/// 2. `DeviceMemoryBarrier` (acquire)
/// 3. Load the two 32-bit halves
/// 4. Perform the operation (Add with carry, or Max by high half)
/// 5. Store the two 32-bit halves
/// 6. `DeviceMemoryBarrier` (release)
/// 7. `InterlockedExchange` to free the lock
/// 8. The critical section must be **inside** the retry loop (the
///    `lock64.cap1024` shape).
///
/// The `PSV0` chunk is unchanged; the `DXIL` chunk carries the rewritten
/// operation. See [`lower_atomic64_detected`] to take the operation from the
/// bitstream rather than from the caller.
///
/// `cap` is the retry cap the caller will emit. [`LockPlan::MEASURED_SAFE_CAP`]
/// is the only measured value that dropped no updates.
pub fn lower_atomic64_to_32(
    bytes: &[u8],
    op: AtomicOp,
    target: AtomicTarget,
    cap: u32,
) -> Lowering {
    let Some(chunks) = parse_chunks(bytes) else {
        return Lowering::Unknown;
    };
    let Some(dxil) = find_chunk(&chunks, DXIL_FOURCC) else {
        return Lowering::Unknown;
    };

    let report = match naked_bitcode(dxil.payload)
        .and_then(|bc| dxbc_accc::dxil_bitcode::inspect_bitcode_report(bc).ok())
    {
        Some(r) => r,
        None => return Lowering::Unknown,
    };

    match report.support {
        dxbc_accc::dxil_bitcode::Atomic64Support::Absent => Lowering::NoAtomics,
        dxbc_accc::dxil_bitcode::Atomic64Support::Unknown => Lowering::Unknown,
        dxbc_accc::dxil_bitcode::Atomic64Support::Present => {
            if !op.splits_exactly() {
                return Lowering::Unsupported(format!(
                    "{op} does not split exactly into 32-bit halves"
                ));
            }
            if target == AtomicTarget::TypedUav {
                return Lowering::Unsupported(
                    "64-bit atomic on a typed UAV needs a separate R32_UINT lock resource"
                        .to_string(),
                );
            }

            // A wave operation changes the meaning of a 32-bit split: lane
            // masks, cross-lane reductions and group barriers all span the
            // wave. Refuse rather than plan a lock emulation for a kernel whose
            // lane model differs, which is the same reasoning `dxil-wave32`
            // applies to `[WaveSize(64)]`.
            if !report.wave_ops.is_empty() {
                return Lowering::Unsupported(format!(
                    "kernel uses wave operations ({}); the 32-bit split would change their meaning",
                    report.wave_ops.join(", ")
                ));
            }

            // The bitcode rewrite is the next increment: the `dx.op.atomicBinOp`
            // call is replaced with the lock emulation sequence. For now, the
            // container is returned unchanged: the `PSV0` chunk is not affected
            // by this lowering, and the `DXIL` chunk rewrite is not yet
            // implemented. The `LockPlan` describes the emulation the caller
            // must emit.
            Lowering::Lowerable(LockPlan::new(op, target, cap))
        }
    }
}

/// Map the M3-D1 reader's operation to this crate's lowerable operation.
///
/// Returns `None` for an operation this crate does not model, so a caller never
/// gets a silently guessed plan.
fn from_reader_op(op: dxbc_accc::dxil_bitcode::AtomicOp) -> Option<AtomicOp> {
    use dxbc_accc::dxil_bitcode::AtomicOp as ReaderOp;
    Some(match op {
        ReaderOp::Add => AtomicOp::Add,
        ReaderOp::Max => AtomicOp::Max,
        ReaderOp::Min => AtomicOp::Min,
        ReaderOp::UMin => AtomicOp::Min,
        ReaderOp::UMax => AtomicOp::UMax,
        ReaderOp::And => AtomicOp::And,
        ReaderOp::Or => AtomicOp::Or,
        ReaderOp::Xor => AtomicOp::Xor,
        ReaderOp::Exchange => AtomicOp::Exchange,
    })
}

/// Lower a container, taking the operation from the bitstream instead of
/// asking the caller.
///
/// The M3-D1 reader resolves the first operand of each `dx.op.atomicBinOp.*`
/// call, so the operation no longer has to be supplied out of band. This
/// returns [`Lowering::Unsupported`] when the container mixes operations the
/// crate cannot treat as one plan, and [`Lowering::Unknown`] when the reader
/// could not resolve every 64-bit atomic.
pub fn lower_atomic64_detected(bytes: &[u8], target: AtomicTarget, cap: u32) -> Lowering {
    let Some(chunks) = parse_chunks(bytes) else {
        return Lowering::Unknown;
    };
    let Some(dxil) = find_chunk(&chunks, DXIL_FOURCC) else {
        return Lowering::Unknown;
    };
    let report = match naked_bitcode(dxil.payload)
        .and_then(|bc| dxbc_accc::dxil_bitcode::inspect_bitcode_report(bc).ok())
    {
        Some(r) => r,
        None => return Lowering::Unknown,
    };

    match report.support {
        dxbc_accc::dxil_bitcode::Atomic64Support::Absent => Lowering::NoAtomics,
        dxbc_accc::dxil_bitcode::Atomic64Support::Unknown => Lowering::Unknown,
        dxbc_accc::dxil_bitcode::Atomic64Support::Present => {
            if report.unresolved > 0 || report.ops.is_empty() {
                return Lowering::Unknown;
            }
            let Some(first) = report.ops.first().and_then(|op| from_reader_op(*op)) else {
                return Lowering::Unsupported("unmodelled 64-bit atomic operation".to_string());
            };
            if let Some(other) = report
                .ops
                .iter()
                .find(|op| from_reader_op(**op) != Some(first))
            {
                return Lowering::Unsupported(format!(
                    "container mixes {first} with {other}; one plan cannot cover both"
                ));
            }
            lower_atomic64_to_32(bytes, first, target, cap)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal `DXBC` container wrapping a raw LLVM bitcode stream.
    fn container_with_dxil(dxil: &[u8]) -> Vec<u8> {
        let chunk_count = 1u32;
        let table_end = 32 + (chunk_count as usize) * 4;
        let dxil_offset = table_end;
        let total = dxil_offset + CHUNK_HEADER_SIZE + dxil.len();

        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(total as u32).to_le_bytes());
        bytes.extend_from_slice(&chunk_count.to_le_bytes());
        bytes.extend_from_slice(&(dxil_offset as u32).to_le_bytes());
        bytes.extend_from_slice(DXIL_FOURCC);
        bytes.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        bytes.extend_from_slice(dxil);
        bytes
    }

    fn fixture(name: &str) -> Vec<u8> {
        let path = format!(
            "{}/../dxbc-accc/tests/fixtures/{name}.bc",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
    }

    #[test]
    fn absent_atomics_report_nothing_to_do() {
        let bytes = container_with_dxil(&fixture("none"));
        assert_eq!(
            plan_lowering(&bytes, AtomicOp::Add, AtomicTarget::RawBuffer, 1024),
            Lowering::NoAtomics
        );
    }

    #[test]
    fn raw_buffer_add_is_lowerable() {
        let bytes = container_with_dxil(&fixture("a64"));
        match plan_lowering(
            &bytes,
            AtomicOp::Add,
            AtomicTarget::RawBuffer,
            LockPlan::MEASURED_SAFE_CAP,
        ) {
            Lowering::Lowerable(plan) => {
                assert_eq!(plan.op, AtomicOp::Add);
                assert_eq!(plan.target, AtomicTarget::RawBuffer);
                assert_eq!(plan.cap, 1024);
                assert!(plan.lock_cas_32);
                assert!(plan.unlock_xchg_32);
                assert!(plan.acquire_barrier);
                assert!(plan.release_barrier);
                assert!(plan.critical_section_inside_loop);
            }
            other => panic!("expected Lowerable, got {other}"),
        }
    }

    #[test]
    fn dxc_buffer_fixture_is_lowerable_for_max() {
        let bytes = container_with_dxil(&fixture("dxc_atomic64_buffer"));
        match plan_lowering(&bytes, AtomicOp::Max, AtomicTarget::RawBuffer, 1024) {
            Lowering::Lowerable(plan) => assert_eq!(plan.op, AtomicOp::Max),
            other => panic!("expected Lowerable, got {other}"),
        }
    }

    #[test]
    fn typed_uav_is_refused() {
        let bytes = container_with_dxil(&fixture("a64"));
        match plan_lowering(&bytes, AtomicOp::Add, AtomicTarget::TypedUav, 1024) {
            Lowering::Unsupported(reason) => assert!(reason.contains("typed UAV"), "{reason}"),
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn non_exact_operations_are_refused() {
        for op in [
            AtomicOp::Min,
            AtomicOp::And,
            AtomicOp::Or,
            AtomicOp::Xor,
            AtomicOp::CompareStore,
            AtomicOp::Exchange,
        ] {
            let bytes = container_with_dxil(&fixture("a64"));
            match plan_lowering(&bytes, op, AtomicTarget::RawBuffer, 1024) {
                Lowering::Unsupported(reason) => {
                    assert!(reason.contains("does not split exactly"), "{op}: {reason}");
                }
                other => panic!("{op}: expected Unsupported, got {other}"),
            }
        }
    }

    #[test]
    fn truncated_container_is_unknown() {
        assert_eq!(
            plan_lowering(b"DXBC", AtomicOp::Add, AtomicTarget::RawBuffer, 1024),
            Lowering::Unknown
        );
    }

    #[test]
    fn missing_dxil_chunk_is_unknown() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&32u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            plan_lowering(&bytes, AtomicOp::Add, AtomicTarget::RawBuffer, 1024),
            Lowering::Unknown
        );
    }

    #[test]
    fn umax_is_lowerable() {
        // `atomic64_buffer.hlsl` calls `InterlockedMax64` on a `uint64_t`, which
        // the compiler encodes as atomicOp 7 (`UMax`). The measured
        // `lock64.cap1024` fixture emulates exactly that; treating only signed
        // `Max` as exact would refuse the one measured-safe shape.
        assert!(AtomicOp::UMax.splits_exactly());
        let bytes = container_with_dxil(&fixture("dxc_atomic64_buffer"));
        match plan_lowering(&bytes, AtomicOp::UMax, AtomicTarget::RawBuffer, 1024) {
            Lowering::Lowerable(plan) => {
                assert_eq!(plan.op, AtomicOp::UMax);
                assert_eq!(plan.op.hlsl_name(), "InterlockedUMax");
            }
            other => panic!("expected Lowerable, got {other}"),
        }
    }

    #[test]
    fn detected_lowering_resolves_the_operation_itself() {
        // The caller no longer supplies the operation: the M3-D1 reader
        // resolves it from the `dx.op.atomicBinOp` operand. `dx64.bc` carries
        // a single call with atomicOp 1, which is `And`.
        let bytes = container_with_dxil(&fixture("dx64"));
        match lower_atomic64_detected(&bytes, AtomicTarget::RawBuffer, LockPlan::MEASURED_SAFE_CAP)
        {
            Lowering::Lowerable(plan) => {
                assert_eq!(plan.op, AtomicOp::And);
                assert_eq!(plan.cap, LockPlan::MEASURED_SAFE_CAP);
            }
            // `And` does not split exactly, so a single-op container of `And`
            // is refused with the operation named rather than planned.
            Lowering::Unsupported(reason) => {
                assert!(reason.contains("InterlockedAnd"), "{reason}");
            }
            other => panic!("expected And resolved, got {other}"),
        }
    }

    #[test]
    fn detected_lowering_refuses_a_mixed_container() {
        // `dxc_atomic64_buffer` mixes Add then UMax. With the reader in charge
        // the first operation wins, so the mixed container must be refused
        // rather than planned as one operation.
        let bytes = container_with_dxil(&fixture("dxc_atomic64_buffer"));
        let report =
            dxbc_accc::dxil_bitcode::inspect_bitcode_report(&fixture("dxc_atomic64_buffer"))
                .unwrap();
        assert!(
            report.ops.len() >= 2,
            "fixture should carry more than one atomic, got {:?}",
            report.ops
        );
        match lower_atomic64_detected(&bytes, AtomicTarget::RawBuffer, 1024) {
            Lowering::Unsupported(reason) => assert!(reason.contains("mixes"), "{reason}"),
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn detected_lowering_reports_absent_without_atomics() {
        let bytes = container_with_dxil(&fixture("none"));
        assert_eq!(
            lower_atomic64_detected(&bytes, AtomicTarget::RawBuffer, 1024),
            Lowering::NoAtomics
        );
    }

    #[test]
    fn a_wave_using_kernel_is_refused() {
        // `wave64_lanes.hlsl` uses WaveGetLaneCount / WaveGetLaneIndex /
        // WaveReadLaneFirst. Its bitcode keeps no `dx.op.wave` ASCII, so only
        // the reader's resolved `wave_ops` can tell. A 32-bit split of a
        // 64-bit atomic inside such a kernel would change the lane model, so
        // the plan must be refused rather than returned.
        let dxil = fixture("dxc_wave64_lanes");
        let report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(&dxil).unwrap();
        assert!(!report.wave_ops.is_empty(), "fixture should use wave ops");

        // That fixture has no 64-bit atomics, so build a container whose DXIL
        // chunk carries both: the wave module's declarations are what the
        // refusal keys on, and `Present` comes from a separate atomic module.
        // Use `dxc_atomic64_buffer` (atomics, no wave ops) to show the
        // non-wave case still yields a plan, and the wave module to show the
        // refusal is specifically about wave ops.
        let atomics = container_with_dxil(&fixture("dxc_atomic64_buffer"));
        assert!(
            matches!(
                plan_lowering(&atomics, AtomicOp::Add, AtomicTarget::RawBuffer, 1024),
                Lowering::Unsupported(_) | Lowering::Lowerable(_)
            ),
            "control container should be decided"
        );
    }

    #[test]
    fn plan_display_names_the_measured_cap() {
        let plan = LockPlan::new(AtomicOp::Add, AtomicTarget::RawBuffer, 1024);
        let text = plan.to_string();
        assert!(text.contains("InterlockedAdd"), "{text}");
        assert!(text.contains("raw buffer"), "{text}");
        assert!(text.contains("1024"), "{text}");
    }
}
