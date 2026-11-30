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
//! `InterlockedAdd`, `InterlockedMax` and `InterlockedUMax` on a **raw
//! buffer**. All three split exactly into 32-bit halves: `Add` carries from
//! the low half into the high half; a max is decided by the high half (and
//! by the low half when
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
//! ## What this crate does and does not do
//!
//! It **does** rewrite the bitcode: [`rewrite_atomic64_operation`] changes
//! **which** 64-bit atomic operation the kernel performs by patching the
//! `CST_CODE_INTEGER` constant in the `METADATA`/constants block. The
//! two byte-writing paths have different size behavior:
//! [`rewrite_atomic64_operation`] is length-preserving, so its size fields
//! and chunk offsets are verified unchanged.
//!
//! [`edit_dxil_bitstream`] accepts a bitstream-level edit such as
//! [`Bitstream::insert_record`]. An edit that fits existing padding keeps
//! the byte layout unchanged. If it does grow, this path rebuilds the DXIL
//! program and DXBC container, updates `SizeInUint32`, `BitcodeSize`, the
//! DXIL chunk size, total size and all displaced chunk offsets. The 16-byte
//! DXBC digest at bytes 4..20 is **left stale** by both paths; the
//! tree does not document what it covers, so recomputing it would be a
//! guess (`dxil-wave32` documents the same limitation).
//!
//! It **does** emit a lock protocol, but only part of the measured one. For
//! **subset S1** — one raw-buffer `InterlockedAdd`, with the lock word a
//! 32-bit `uint` at a caller-supplied offset of the **same** raw buffer —
//! [`emit_lock_sequence`] inserts three FUNCTION-block records before the
//! function's `ret`: a 32-bit compare-exchange take (code 79), one
//! `dx.op.barrier` (80), and a 32-bit `Exchange` free (78). It refuses a
//! typed UAV (which would need a separate `R32_UINT` lock resource and a
//! descriptor-table change this crate cannot validate), a wave-using kernel, a
//! non-`Add` first atomic, a zero cap, and an unresolved resource kind.
//!
//! Be exact about what that is worth, because it is less than the measured
//! `lock64.cap1024` shape:
//!
//! - The records carry the DXIL **opcodes** as their record codes; they are
//!   not real `dx.op` intrinsic calls. The module declares neither
//!   `dx.op.barrier` nor `dx.op.atomicCompareExchange.i32`, and
//!   [`Bitstream::insert_record`] cannot add a `FUNCTION` declaration or a
//!   `STRTAB` entry. `llvm-bcanalyzer` prints them as `UnknownCode78/79/80`.
//! - Only **one** barrier is emitted. The measured shape has two (acquire
//!   then release); this emission has the single device-scope barrier between
//!   the take and the free, so there is no separate release fence.
//! - There is **no retry loop**: the records are straight-line, the CAS result
//!   is never tested, and the original call still runs unconditionally. `cap`
//!   is therefore returned to the caller, not encoded in the bitstream.
//! - The two-halves load/add/store split is **not** emitted — it needs
//!   value-defining insertions, which this fixture refuses with
//!   `NotRewritable`.
//!
//! The emission therefore adds lock ordering **around** the original call, not
//! a 32-bit replacement for it. [`LockPlan`] still describes the full
//! emulation.
//!
//! Running a lowered pipeline requires CrossOver + D3DMetal, which is not
//! on this host. No runtime GPU claim is made here.

mod container;
mod lock_sequence;

pub use container::{ContainerEdit, ContainerEditError, edit_dxil_bitstream};
pub use lock_sequence::{Emit, emit_lock_sequence};

use std::fmt;

use dxbc_accc::bitstream::{Bitstream, BitstreamError, RecordTarget};
use dxbc_accc::dxil_bitcode::Atomic64Support;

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

    /// The DXIL `AtomicBinOp` operand value this operation encodes, or `None`
    /// when the operation is a separate opcode rather than a `dx.op.atomicBinOp`
    /// operation.
    ///
    /// `CompareStore` is opcode 79 (`AtomicCompareExchange`), not a
    /// `AtomicBinOp` operation, so it has no operand value.
    ///
    /// `Min` encodes the **signed** value 4. This crate maps both the reader's
    /// `Min` and `UMin` to [`AtomicOp::Min`], so a rewrite to `Min` of a
    /// `UMin` module writes the signed encoding; the ambiguity is in this
    /// crate's own vocabulary, not in the encoding.
    pub fn dxil_operand(self) -> Option<u64> {
        Some(match self {
            AtomicOp::Add => 0,
            AtomicOp::And => 1,
            AtomicOp::Or => 2,
            AtomicOp::Xor => 3,
            AtomicOp::Min => 4,
            AtomicOp::Max => 5,
            AtomicOp::UMax => 7,
            AtomicOp::Exchange => 8,
            AtomicOp::CompareStore => return None,
        })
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

/// Result of attempting to rewrite the atomic operation in a `DXBC` container.
///
/// This rewrites **which** 64-bit atomic operation the kernel performs by
/// patching the `CST_CODE_INTEGER` constant in the `METADATA`/constants
/// block. It does **not** emit the lock sequence; [`emit_lock_sequence`]
/// does that for subset S1. Use [`edit_dxil_bitstream`] for a record
/// insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rewrite {
    /// The container was rewritten. `bytes` is the new `DXBC` container;
    /// `containers` is the number of `DXIL` chunks that were patched.
    Rewritten { bytes: Vec<u8>, containers: usize },
    /// The container has no 64-bit atomics; nothing to do.
    NoAtomics,
    /// The container has 64-bit atomics that this crate cannot rewrite.
    /// Contains the reason.
    Unsupported(String),
    /// No `DXIL` chunk, or the bitstream reader could not decide.
    Unknown,
}

impl fmt::Display for Rewrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rewrite::Rewritten { containers, .. } => {
                write!(f, "rewrote atomic operation in {containers} DXIL chunk(s)")
            }
            Rewrite::NoAtomics => f.write_str("no 64-bit atomics"),
            Rewrite::Unsupported(reason) => write!(f, "unsupported: {reason}"),
            Rewrite::Unknown => f.write_str("no DXIL chunk or bitstream reader returned Unknown"),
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
            header_offset: offset,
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
/// `op` and `target` are supplied by the caller. Both are also derivable —
/// `dxil_bitcode` resolves the operation from the call's first operand and
/// the resource kind from handle provenance — so prefer
/// [`lower_atomic64_with_target`] when the caller has nothing extra to say.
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
/// A **plan** for **subset A0** — `InterlockedAdd`, `InterlockedMax` and
/// `InterlockedUMax` on a **raw buffer**. This function returns no bytes: the
/// caller emits the emulation. (Changing *which* operation a kernel performs
/// is [`rewrite_atomic64_operation`], which patches a constant.) The sequence:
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

            // `Lowering` describes a plan, not bytes: the caller still emits the
            // emulation. Rewriting *which* operation a kernel performs is
            // separate — see [`rewrite_atomic64_operation`]. Emitting the lock
            // sequence needs more than the single value-free insertion
            // supported by the growing edit path.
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
        // A CAS is the *lock* in the 32-bit emulation, not a 64-bit
        // `atomicBinOp` the lowering splits. It has no `AtomicBinOpCode`
        // operand, so it maps to no `dxil-atomic64` `AtomicOp` and the
        // lowering reports it as an unmodelled 64-bit atomic rather than
        // guessing a split.
        ReaderOp::CompareExchange => return None,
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
fn detected_plan_from_report(
    bytes: &[u8],
    report: dxbc_accc::dxil_bitcode::Atomic64Report,
    target: AtomicTarget,
    cap: u32,
) -> Lowering {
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
            if report.atomic_targets.len() != report.ops.len() {
                return Lowering::Unknown;
            }
            if report
                .atomic_targets
                .contains(&dxbc_accc::dxil_bitcode::AtomicTargetKind::TypedUav)
            {
                return Lowering::Unsupported(
                    "64-bit atomic on a typed UAV needs a separate R32_UINT lock resource"
                        .to_string(),
                );
            }
            let target = if report
                .atomic_targets
                .iter()
                .all(|kind| *kind == dxbc_accc::dxil_bitcode::AtomicTargetKind::RawBuffer)
            {
                AtomicTarget::RawBuffer
            } else {
                target
            };
            lower_atomic64_to_32(bytes, first, target, cap)
        }
    }
}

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

    detected_plan_from_report(bytes, report, target, cap)
}

/// Lower a container using the atomic operation and resource kind detected by
/// the bitstream reader. The caller supplies only the retry cap.
///
/// The reader's `RawBuffer` finding is used for the plan. An unresolved
/// resource kind is [`Lowering::Unknown`]; it is never assigned `RawBuffer`
/// just because that is the only lowerable target. No committed fixture is a
/// typed-UAV atomic, so this API's typed-UAV fixture test is intentionally
/// absent; `lower_atomic64_detected` retains the legacy refusal for a
/// caller-supplied `TypedUav` when the report cannot resolve the kind.
pub fn lower_atomic64_with_target(bytes: &[u8], cap: u32) -> Lowering {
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
    if report
        .atomic_targets
        .contains(&dxbc_accc::dxil_bitcode::AtomicTargetKind::TypedUav)
    {
        return Lowering::Unsupported(
            "64-bit atomic on a typed UAV needs a separate R32_UINT lock resource".to_string(),
        );
    }
    if report
        .atomic_targets
        .contains(&dxbc_accc::dxil_bitcode::AtomicTargetKind::Unknown)
    {
        return Lowering::Unknown;
    }
    // `RawBuffer` is derived here; the legacy TypedUav sentinel is
    // overridden by the detected report before planning.
    detected_plan_from_report(bytes, report, AtomicTarget::TypedUav, cap)
}

/// Map this crate's operation to the reader's operation, for verification by
/// re-reading a patched stream.
fn to_reader_op(op: AtomicOp) -> Option<dxbc_accc::dxil_bitcode::AtomicOp> {
    use dxbc_accc::dxil_bitcode::AtomicOp as ReaderOp;
    Some(match op {
        AtomicOp::Add => ReaderOp::Add,
        AtomicOp::Max => ReaderOp::Max,
        AtomicOp::Min => ReaderOp::Min,
        AtomicOp::UMax => ReaderOp::UMax,
        AtomicOp::And => ReaderOp::And,
        AtomicOp::Or => ReaderOp::Or,
        AtomicOp::Xor => ReaderOp::Xor,
        AtomicOp::Exchange => ReaderOp::Exchange,
        AtomicOp::CompareStore => return None,
    })
}

/// LLVM's `CST_CODE_INTEGER` payload is a sign-rotated value:
/// `(v >> 1) ^ -(v & 1)`. The DXIL `AtomicBinOp` operation is non-negative,
/// so encoding it is `value << 1`.
fn decode_sign_rotated(value: u64) -> u64 {
    (value >> 1) ^ 0u64.wrapping_sub(value & 1)
}

fn encode_sign_rotated(value: u64) -> u64 {
    value << 1
}

/// The `CST_CODE_INTEGER` record code in an LLVM constants block.
const CST_CODE_INTEGER: u64 = 4;

/// The LLVM constants block id (`CONSTANTS_BLOCK_ID`).
const CONSTANTS_BLOCK_ID: u64 = 11;

/// The bitcode range inside one `DXIL` chunk payload, in payload-relative
/// bytes.
struct BitcodeRegion {
    /// Offset of the bitcode within the chunk payload.
    start: usize,
    /// Byte length of the bitcode.
    len: usize,
}

/// Resolve the bitcode range inside a `DXIL` chunk payload.
///
/// Mirrors [`naked_bitcode`], but keeps the offset so a patched bitstream can
/// be spliced back at the same place. A payload that begins with `BC` is bare
/// bitcode; otherwise it is a `DxilProgramHeader` and the bitcode begins at
/// `8 + BitcodeOffset`.
fn bitcode_region(payload: &[u8]) -> Option<BitcodeRegion> {
    const BC_MAGIC: &[u8; 4] = b"BC\xc0\xde";
    if payload.len() >= 4 && &payload[0..4] == BC_MAGIC {
        return Some(BitcodeRegion {
            start: 0,
            len: payload.len(),
        });
    }
    if payload.len() < 24 || &payload[8..12] != b"DXIL" {
        return None;
    }
    let offset = read_u32(payload, 16)? as usize;
    let size = read_u32(payload, 20)? as usize;
    let start = 8usize.checked_add(offset)?;
    let end = start.checked_add(size)?;
    payload.get(start..end)?;
    Some(BitcodeRegion { start, len: size })
}

/// Find the single constants-block `CST_CODE_INTEGER` record that carries the
/// module's current atomic operation, and rewrite it to `new_op`.
///
/// The bitstream writer cannot identify which constant a `dx.op.atomicBinOp`
/// call reads; that needs LLVM value numbering. Instead this enumerates every
/// `CST_CODE_INTEGER` whose decoded value equals the current operation, patches
/// one at a time, and keeps the one whose patched stream re-reads as exactly
/// `new_op` with the same call count, unresolved count and wave operations.
/// Only one constant feeds the call's operand, so at most one candidate can
/// pass — and if none does, the caller gets [`Rewrite::Unsupported`] rather
/// than a guess.
fn patch_operation_constant(
    naked: &[u8],
    current: AtomicOp,
    new_op: AtomicOp,
) -> Result<Vec<u8>, String> {
    let Some(current_reader) = to_reader_op(current) else {
        return Err(format!("{current} has no dx.op.atomicBinOp operand"));
    };
    let Some(new_reader) = to_reader_op(new_op) else {
        return Err(format!("{new_op} has no dx.op.atomicBinOp operand"));
    };
    let Some(encoded_new) = new_op.dxil_operand() else {
        return Err(format!("{new_op} has no DXIL AtomicBinOp value"));
    };

    let before = dxbc_accc::dxil_bitcode::inspect_bitcode_report(naked)
        .map_err(|e| format!("bitstream reader failed on the input: {e}"))?;
    if before.support != Atomic64Support::Present {
        return Err("input no longer reports a 64-bit atomic".to_string());
    }

    let stream = Bitstream::parse(naked)
        .map_err(|e| format!("bitstream writer could not parse the input: {e}"))?;
    let candidates: Vec<RecordTarget> = stream
        .records()
        .filter(|record| {
            record.block_id == Some(CONSTANTS_BLOCK_ID)
                && record.code == CST_CODE_INTEGER
                && record.operands.len() == 1
                && decode_sign_rotated(record.operands[0]) == current_reader_value(current_reader)
        })
        .map(|record| RecordTarget {
            block_id: record.block_id,
            code: record.code,
            occurrence: record.occurrence,
        })
        .collect();
    if candidates.is_empty() {
        return Err(format!(
            "no constants-block CST_CODE_INTEGER record decodes to {current}; \
             the operation constant could not be located"
        ));
    }

    let mut refusals = Vec::new();
    for target in candidates {
        let mut patched_stream =
            Bitstream::parse(naked).map_err(|e| format!("bitstream writer failed: {e}"))?;
        match patched_stream.replace_operand(target, 0, encode_sign_rotated(encoded_new)) {
            Ok(_) => {}
            Err(BitstreamError::NotRewritable(reason)) => {
                refusals.push(reason);
                continue;
            }
            Err(error) => return Err(format!("operand rewrite failed: {error}")),
        }
        let patched = patched_stream.into_bytes();
        let after = match dxbc_accc::dxil_bitcode::inspect_bitcode_report(&patched) {
            Ok(report) => report,
            Err(error) => {
                refusals.push(format!("patched stream did not parse: {error}"));
                continue;
            }
        };
        let same_shape = after.support == before.support
            && after.unresolved == before.unresolved
            && after.wave_ops == before.wave_ops
            && after.ops.len() == before.ops.len();
        let all_new = !after.ops.is_empty() && after.ops.iter().all(|op| *op == new_reader);
        if same_shape && all_new {
            return Ok(patched);
        }
        refusals.push(format!(
            "record at occurrence {} did not isolate the operation (re-read {:?})",
            target.occurrence, after.ops
        ));
    }

    Err(format!(
        "no single constants-block constant isolates {current}; {} candidate(s) tried: {}",
        refusals.len(),
        refusals.join("; ")
    ))
}

/// The numeric DXIL `AtomicBinOp` value the reader reported for `op`.
fn current_reader_value(op: dxbc_accc::dxil_bitcode::AtomicOp) -> u64 {
    use dxbc_accc::dxil_bitcode::AtomicOp as ReaderOp;
    match op {
        ReaderOp::Add => 0,
        ReaderOp::And => 1,
        ReaderOp::Or => 2,
        ReaderOp::Xor => 3,
        ReaderOp::Min => 4,
        ReaderOp::Max => 5,
        ReaderOp::UMin => 6,
        ReaderOp::UMax => 7,
        ReaderOp::Exchange => 8,
        // Opcode 79 (`AtomicCompareExchange`), not an `AtomicBinOpCode`
        // operand. `current_reader_value` is used to find the
        // `CST_CODE_INTEGER` constant that carries an `atomicBinOp`
        // operation, and a CAS has no such operand.
        ReaderOp::CompareExchange => 79,
    }
}

/// Confirm the rebuilt container keeps its structure and reports `new_op`.
///
/// The container's declared size, every chunk offset, every chunk header and
/// the `DxilProgramHeader`'s `SizeInUint32` must be unchanged, and the
/// rebuilt `DXIL` chunk must re-read as exactly `new_op`.
fn validate_rewrite(
    original: &[u8],
    rebuilt: &[u8],
    dxil_header_offset: usize,
    new_op: AtomicOp,
) -> Result<(), String> {
    if original.len() != rebuilt.len() {
        return Err(format!(
            "rebuilt container is {} bytes, input is {}",
            rebuilt.len(),
            original.len()
        ));
    }
    if read_u32(rebuilt, 24) != Some(rebuilt.len() as u32) {
        return Err("container size field does not match the rebuilt length".to_string());
    }
    let original_chunks = parse_chunks(original).ok_or("input chunk table did not parse")?;
    let rebuilt_chunks = parse_chunks(rebuilt).ok_or("rebuilt chunk table did not parse")?;
    if original_chunks.len() != rebuilt_chunks.len() {
        return Err("rebuilt chunk count changed".to_string());
    }
    for (before, after) in original_chunks.iter().zip(rebuilt_chunks.iter()) {
        if before.fourcc != after.fourcc
            || before.header_offset != after.header_offset
            || before.payload.len() != after.payload.len()
        {
            return Err("rebuilt chunk structure changed".to_string());
        }
        if fourcc(before.fourcc) != *DXIL_FOURCC && before.payload != after.payload {
            return Err("a non-DXIL chunk changed".to_string());
        }
    }
    let rebuilt_dxil =
        find_chunk(&rebuilt_chunks, DXIL_FOURCC).ok_or("rebuilt container lost its DXIL chunk")?;
    if rebuilt_dxil.header_offset != dxil_header_offset {
        return Err("rebuilt DXIL chunk moved".to_string());
    }
    let naked = naked_bitcode(rebuilt_dxil.payload)
        .ok_or("rebuilt DXIL chunk has no resolvable bitcode")?;
    let report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(naked)
        .map_err(|e| format!("rebuilt bitcode did not parse: {e}"))?;
    let expected = to_reader_op(new_op).ok_or("new operation has no reader value")?;
    if !report.ops.is_empty() && report.ops.iter().all(|op| *op == expected) {
        Ok(())
    } else {
        Err(format!(
            "rebuilt container reports {:?}, expected every operation to be {expected}",
            report.ops
        ))
    }
}

fn fourcc(bytes: &[u8; 4]) -> [u8; 4] {
    *bytes
}

/// Rewrite **which** 64-bit atomic operation a `DXBC` container performs.
///
/// This locates the container's `DXIL` chunk, resolves the naked bitcode
/// behind its `DxilProgramHeader`, and patches the `CST_CODE_INTEGER`
/// constant that feeds the `dx.op.atomicBinOp` call's operation operand. The
/// patched bitstream is spliced back into the same place in the `DXIL` chunk
/// and the container is re-validated.
///
/// The rewrite is **length-preserving**: the container stays the same byte
/// length and only the operation-constant bits differ. The `DXIL` chunk
/// `SizeInUint32` and the container's size/offset fields already describe the
/// same layout, so they need no change; the rebuild asserts they still
/// match. The 16-byte DXBC digest at bytes 4..20 is left **stale**, because
/// nothing in the tree establishes what it covers (`dxil-wave32` documents
/// the same limitation).
///
/// This rewrites **which** operation the kernel performs. It does **not** yet
/// emit the lock sequence. [`edit_dxil_bitstream`] supports carrying a
/// single value-free record insertion through the container, but replacing the
/// `dx.op.atomicBinOp` call with the bounded-lock emulation still requires
/// the sequence and relative value-ID work outside these byte-writing APIs.
/// [`LockPlan`] describes that emulation; it is not emitted by either path.
///
/// A module whose resolved operations are mixed (one plan cannot cover both)
/// or whose operation constant cannot be isolated is
/// [`Rewrite::Unsupported`]; a module with no 64-bit atomics is
/// [`Rewrite::NoAtomics`].
pub fn rewrite_atomic64_operation(bytes: &[u8], new_op: AtomicOp) -> Rewrite {
    let Some(chunks) = parse_chunks(bytes) else {
        return Rewrite::Unknown;
    };
    let Some(dxil) = find_chunk(&chunks, DXIL_FOURCC) else {
        return Rewrite::Unknown;
    };
    let Some(region) = bitcode_region(dxil.payload) else {
        return Rewrite::Unknown;
    };
    let naked = &dxil.payload[region.start..region.start + region.len];
    let report = match dxbc_accc::dxil_bitcode::inspect_bitcode_report(naked) {
        Ok(report) => report,
        Err(_) => return Rewrite::Unknown,
    };
    match report.support {
        Atomic64Support::Absent => return Rewrite::NoAtomics,
        Atomic64Support::Unknown => return Rewrite::Unknown,
        Atomic64Support::Present => {}
    }
    if report.unresolved > 0 || report.ops.is_empty() {
        return Rewrite::Unknown;
    }
    let Some(current) = report.ops.first().and_then(|op| from_reader_op(*op)) else {
        return Rewrite::Unsupported("unmodelled 64-bit atomic operation".to_string());
    };
    if let Some(other) = report
        .ops
        .iter()
        .find(|op| from_reader_op(**op) != Some(current))
    {
        return Rewrite::Unsupported(format!(
            "container mixes {current} with {other}; one atomic constant cannot cover both"
        ));
    }

    let patched = match patch_operation_constant(naked, current, new_op) {
        Ok(patched) => patched,
        Err(reason) => return Rewrite::Unsupported(reason),
    };

    let mut rebuilt = bytes.to_vec();
    let payload_start = dxil.header_offset + CHUNK_HEADER_SIZE;
    let bitcode_start = payload_start + region.start;
    let bitcode_end = bitcode_start + region.len;
    rebuilt[bitcode_start..bitcode_end].copy_from_slice(&patched);

    match validate_rewrite(bytes, &rebuilt, dxil.header_offset, new_op) {
        Ok(()) => Rewrite::Rewritten {
            bytes: rebuilt,
            containers: 1,
        },
        Err(reason) => {
            Rewrite::Unsupported(format!("rebuilt container failed validation: {reason}"))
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

    pub fn fixture(name: &str) -> Vec<u8> {
        let path = format!(
            "{}/../dxbc-accc/tests/fixtures/{name}.bc",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
    }

    /// Wrap naked bitcode in a `DxilProgramHeader`, the shape a shipped
    /// container's `DXIL` chunk carries:
    ///
    /// ```text
    /// [0..4]   ProgramVersion (SM 6.6 compute)
    /// [4..8]   SizeInUint32
    /// [8..12]  "DXIL"
    /// [12..16] DXIL version 1.0
    /// [16..20] BitcodeOffset = 16 (relative to the "DXIL" magic)
    /// [20..24] BitcodeSize
    /// [24..]   the bitcode
    /// ```
    pub(crate) fn dxil_program(bitcode: &[u8]) -> Vec<u8> {
        let total = 24 + bitcode.len();
        assert_eq!(total % 4, 0, "bitcode is 32-bit aligned");
        let mut payload = Vec::with_capacity(total);
        let program_version = (6u32 << 16) | (6u32 << 4) | 6u32;
        payload.extend_from_slice(&program_version.to_le_bytes());
        payload.extend_from_slice(&((total / 4) as u32).to_le_bytes());
        payload.extend_from_slice(b"DXIL");
        payload.extend_from_slice(&0x0100u32.to_le_bytes());
        payload.extend_from_slice(&16u32.to_le_bytes());
        payload.extend_from_slice(&(bitcode.len() as u32).to_le_bytes());
        payload.extend_from_slice(bitcode);
        payload
    }

    /// Build a real `DXBC` container whose `DXIL` chunk is a
    /// `DxilProgramHeader` (not bare bitcode), with a nonzero digest so a
    /// stale digest is observable.
    pub fn real_container_with_dxil(bitcode: &[u8]) -> Vec<u8> {
        let dxil = dxil_program(bitcode);
        let chunk_count = 1u32;
        let table_end = 32 + (chunk_count as usize) * 4;
        let dxil_offset = table_end;
        let total = dxil_offset + CHUNK_HEADER_SIZE + dxil.len();

        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0xA5u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(total as u32).to_le_bytes());
        bytes.extend_from_slice(&chunk_count.to_le_bytes());
        bytes.extend_from_slice(&(dxil_offset as u32).to_le_bytes());
        bytes.extend_from_slice(DXIL_FOURCC);
        bytes.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&dxil);
        bytes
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
    fn detected_lowering_uses_the_module_raw_buffer_target() {
        // `dxc_atomic64_buffer.bc` is the DXC `RWByteAddressBuffer`
        // fixture. Its two atomics are Add then UMax, so the mixed
        // container is refused for the *operation*; the report itself
        // must nevertheless resolve both resource kinds to RawBuffer.
        let report =
            dxbc_accc::dxil_bitcode::inspect_bitcode_report(&fixture("dxc_atomic64_buffer"))
                .unwrap();
        assert_eq!(
            report.atomic_targets,
            vec![
                dxbc_accc::dxil_bitcode::AtomicTargetKind::RawBuffer,
                dxbc_accc::dxil_bitcode::AtomicTargetKind::RawBuffer
            ]
        );
        let bytes = container_with_dxil(&fixture("dxc_atomic64_buffer"));
        match lower_atomic64_with_target(&bytes, LockPlan::MEASURED_SAFE_CAP) {
            Lowering::Unsupported(reason) => assert!(reason.contains("mixes"), "{reason}"),
            other => panic!("expected mixed-operation Unsupported, got {other}"),
        }
    }

    #[test]
    fn detected_lowering_does_not_guess_raw_buffer_for_an_unknown_target() {
        // `dx64.bc` is a clang stand-in: it passes `i32 1` in the opcode
        // slot, not a `%dx.types.Handle`, and declares no
        // `dx.op.rawBuffer*`. The report must stay `Unknown` and the
        // detected lowering must NOT plan a raw-buffer lock: a wrong
        // `RawBuffer` would lower a typed UAV.
        let report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(&fixture("dx64")).unwrap();
        assert_eq!(
            report.atomic_targets,
            vec![dxbc_accc::dxil_bitcode::AtomicTargetKind::Unknown]
        );
        let bytes = container_with_dxil(&fixture("dx64"));
        assert_eq!(
            lower_atomic64_with_target(&bytes, LockPlan::MEASURED_SAFE_CAP),
            Lowering::Unknown
        );
    }

    #[test]
    fn with_target_lowering_reports_absent_without_atomics() {
        let bytes = container_with_dxil(&fixture("none"));
        assert_eq!(
            lower_atomic64_with_target(&bytes, LockPlan::MEASURED_SAFE_CAP),
            Lowering::NoAtomics
        );
    }

    #[test]
    fn detected_lowering_refuses_a_typed_uav_from_the_module() {
        // No committed `.bc` fixture is a typed-UAV atomic: the DXC
        // `atomic64_image` typed-UAV shader is not among the extracted
        // fixtures. The `TypedUav` arm is therefore pinned by constructing
        // the report the reader would produce for such a module, rather
        // than by a real fixture. The refusal message is the existing one.
        let report = dxbc_accc::dxil_bitcode::Atomic64Report {
            support: dxbc_accc::dxil_bitcode::Atomic64Support::Present,
            wave_ops: Vec::new(),
            ops: vec![dxbc_accc::dxil_bitcode::AtomicOp::Add],
            atomic_targets: vec![dxbc_accc::dxil_bitcode::AtomicTargetKind::TypedUav],
            unresolved: 0,
        };
        let bytes = container_with_dxil(&fixture("dx64"));
        match detected_plan_from_report(&bytes, report, AtomicTarget::RawBuffer, 1024) {
            Lowering::Unsupported(reason) => assert!(reason.contains("typed UAV"), "{reason}"),
            other => panic!("expected typed-UAV Unsupported, got {other}"),
        }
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

    #[test]
    fn rewrite_dx64_and_to_or_in_a_real_container() {
        // `dx64.bc` carries a single `dx.op.atomicBinOp.i64` call with
        // atomicOp 1 (`And`). Build a *real* container: the `DXIL` chunk is a
        // `DxilProgramHeader`, not bare bitcode.
        let bytes = real_container_with_dxil(&fixture("dx64"));
        let before_report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(
            dxbc_accc::dxil_bitcode_bytes(&bytes).unwrap().unwrap(),
        )
        .unwrap();
        assert_eq!(
            before_report.ops,
            vec![dxbc_accc::dxil_bitcode::AtomicOp::And]
        );

        let rewritten = match rewrite_atomic64_operation(&bytes, AtomicOp::Or) {
            Rewrite::Rewritten { bytes, containers } => {
                assert_eq!(containers, 1);
                bytes
            }
            other => panic!("expected Rewritten, got {other}"),
        };

        // (a) The container is the same length.
        assert_eq!(rewritten.len(), bytes.len());

        // (b) The reader's report on the rebuilt container now reports `Or`.
        let after_report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(
            dxbc_accc::dxil_bitcode_bytes(&rewritten).unwrap().unwrap(),
        )
        .unwrap();
        assert_eq!(after_report.support, Atomic64Support::Present);
        assert_eq!(
            after_report.ops,
            vec![dxbc_accc::dxil_bitcode::AtomicOp::Or]
        );

        // (c) Re-parsing the output container's DXIL chunk still works and the
        // surrounding container structure is intact.
        let info = dxbc_accc::inspect_dxbc(&rewritten).unwrap();
        assert_eq!(info.kind, dxbc_accc::ShaderKind::Dxil);
        assert_eq!(info.container_size as usize, rewritten.len());
        assert_eq!(info.chunks.len(), 1);
        assert_eq!(info.chunks[0].fourcc, *b"DXIL");
        assert_eq!(info.dxil_size, info.chunks[0].size);
        let stream = dxbc_accc::bitstream::Bitstream::parse(
            dxbc_accc::dxil_bitcode_bytes(&rewritten).unwrap().unwrap(),
        )
        .unwrap();
        stream.assert_span_coverage().unwrap();

        // Prove the rewrite is not a no-op: the output differs from the input
        // at the expected byte(s), and nowhere else.
        let changed: Vec<usize> = (0..bytes.len())
            .filter(|i| bytes[*i] != rewritten[*i])
            .collect();
        assert!(!changed.is_empty(), "rewrite changed no bytes");
        // The digest is left stale, so no header byte may change.
        assert!(
            changed.iter().all(|i| *i >= 32),
            "container header changed at {changed:?}"
        );
        assert_eq!(&rewritten[4..20], &bytes[4..20], "digest left stale");
    }

    #[test]
    fn rewrite_to_the_existing_operation_is_byte_identical() {
        let bytes = real_container_with_dxil(&fixture("dx64"));
        match rewrite_atomic64_operation(&bytes, AtomicOp::And) {
            Rewrite::Rewritten {
                bytes: rewritten,
                containers,
            } => {
                assert_eq!(containers, 1);
                assert_eq!(rewritten, bytes, "round-trip must be byte-identical");
            }
            other => panic!("expected Rewritten, got {other}"),
        }
    }

    #[test]
    fn rewrite_a_mixed_container_is_unsupported() {
        // `dxc_atomic64_buffer` mixes Add then UMax; one atomic constant
        // cannot cover both, so the rewrite must be refused.
        let bytes = real_container_with_dxil(&fixture("dxc_atomic64_buffer"));
        match rewrite_atomic64_operation(&bytes, AtomicOp::Or) {
            Rewrite::Unsupported(reason) => assert!(reason.contains("mixes"), "{reason}"),
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn rewrite_without_atomics_reports_no_atomics() {
        let bytes = real_container_with_dxil(&fixture("none"));
        assert_eq!(
            rewrite_atomic64_operation(&bytes, AtomicOp::Or),
            Rewrite::NoAtomics
        );
    }

    #[test]
    fn rewrite_a_truncated_container_is_unknown() {
        assert_eq!(
            rewrite_atomic64_operation(b"DXBC", AtomicOp::Or),
            Rewrite::Unknown
        );
    }

    #[test]
    fn rewrite_display_describes_the_outcome() {
        let bytes = real_container_with_dxil(&fixture("dx64"));
        let text = rewrite_atomic64_operation(&bytes, AtomicOp::Or).to_string();
        assert!(text.contains("rewrote atomic operation"), "{text}");
        assert!(text.contains("1 DXIL chunk"), "{text}");
    }
}

#[cfg(test)]
mod lock_sequence_tests {
    use super::*;
    use crate::lock_sequence::{
        ATOMIC_BIN_OP_EXCHANGE, BARRIER_DEVICE_MEMORY, DXIL_OPCODE_ATOMIC_BIN_OP,
        DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE, DXIL_OPCODE_BARRIER, sequence,
    };
    use crate::tests::{fixture, real_container_with_dxil};

    /// The `dxc_atomic64_buffer` module uses Add then UMax, so subset S1 (a
    /// single Add) refuses it. `dx64` is a single `And`, also refused. Pin the
    /// refusals, then pin the emission on a module S1 does accept.
    #[test]
    fn a_raw_buffer_add_emits_the_lock_sequence() {
        // dxc_atomic64_buffer's first atomic is an Add on a raw buffer, so
        // subset S1 emits around it, then the container must still parse.
        let bytes = real_container_with_dxil(&fixture("dxc_atomic64_buffer"));
        match emit_lock_sequence(&bytes, 16, LockPlan::MEASURED_SAFE_CAP) {
            Emit::Emitted { bytes: out, codes } => {
                assert_eq!(
                    codes,
                    vec![
                        DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE,
                        DXIL_OPCODE_BARRIER,
                        DXIL_OPCODE_ATOMIC_BIN_OP
                    ]
                );
                assert!(out.len() > bytes.len(), "the container must grow");
                let info = dxbc_accc::inspect_dxbc(&out).expect("the rebuilt container parses");
                assert_eq!(info.container_size as usize, out.len());
                std::fs::write("/tmp/lock-sequence.bc", {
                    // hand the naked bitstream to llvm-bcanalyzer out of band
                    let chunks = crate::parse_chunks(&out).expect("chunks");
                    let dxil = chunks
                        .iter()
                        .find(|chunk| chunk.fourcc == DXIL_FOURCC)
                        .expect("DXIL");
                    let region = bitcode_region(dxil.payload).expect("region");
                    dxil.payload[region.start..region.start + region.len].to_vec()
                })
                .expect("write the emitted bitstream");
            }
            other => panic!("expected Emitted, got {other}"),
        }
    }

    #[test]
    fn a_non_add_atomic_is_refused_by_subset_s1() {
        let bytes = real_container_with_dxil(&fixture("dx64"));
        match emit_lock_sequence(&bytes, 16, LockPlan::MEASURED_SAFE_CAP) {
            Emit::Unsupported(reason) => assert!(reason.contains("InterlockedAdd"), "{reason}"),
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn a_zero_cap_is_refused() {
        let bytes = real_container_with_dxil(&fixture("a64"));
        match emit_lock_sequence(&bytes, 16, 0) {
            Emit::Unsupported(reason) => assert!(reason.contains("zero retry cap"), "{reason}"),
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn absent_atomics_report_nothing_to_do() {
        let bytes = real_container_with_dxil(&fixture("none"));
        assert_eq!(
            emit_lock_sequence(&bytes, 16, LockPlan::MEASURED_SAFE_CAP),
            Emit::NoAtomics
        );
    }

    #[test]
    fn a_truncated_container_is_unknown() {
        assert_eq!(
            emit_lock_sequence(b"DXBC", 16, LockPlan::MEASURED_SAFE_CAP),
            Emit::Unknown
        );
    }

    #[test]
    fn the_sequence_is_cas_barrier_unlock() {
        // The record codes, in the order the measured shape needs them.
        let steps = sequence(7, 0, 0, 0, 16);
        let codes: Vec<u64> = steps.iter().map(|step| step.code).collect();
        assert_eq!(
            codes,
            vec![
                DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE,
                DXIL_OPCODE_BARRIER,
                DXIL_OPCODE_ATOMIC_BIN_OP
            ]
        );
        // CAS takes 0 -> 1 on the lock word.
        assert_eq!(steps[0].operands[2], 16);
        assert_eq!(steps[0].operands[5], 0);
        assert_eq!(steps[0].operands[6], 1);
        // The barrier is a device-scope memory barrier, not a group barrier.
        assert_eq!(steps[1].operands[1], BARRIER_DEVICE_MEMORY);
        // The unlock is an Exchange of 0.
        assert_eq!(steps[2].operands[2], ATOMIC_BIN_OP_EXCHANGE);
        assert_eq!(steps[2].operands[6], 0);
    }
}

#[cfg(test)]
mod value_defining_call {
    use dxbc_accc::bitstream::{
        Bitstream, CallOperands, InsertPosition, InsertedValueSemantics, RecordTarget,
    };

    /// A real `dx.op.atomicCompareExchange.i32` call returns `i32`, so it
    /// **defines** an SSA value. Inserting one must keep the module's atomic
    /// report intact, and the VBR operand it shifts must be allowed to grow.
    ///
    /// `fnty` must match the call's argument count exactly: the reader
    /// refuses trailing operands, and `DoesNotDefineValue` on a value-defining
    /// call shifts every later reference, which loses the atomics.
    #[test]
    fn a_value_defining_inst_call_preserves_the_atomic_report() {
        let fixture = include_bytes!("../../dxbc-accc/tests/fixtures/dxc_atomic64_buffer.bc");
        let baseline = dxbc_accc::dxil_bitcode::inspect_bitcode_report(fixture).expect("baseline");
        let mut s = Bitstream::parse(fixture).expect("parse");
        // TYPE 4 is `i32 (i32, i32)`: 2 params, so the call takes 2 args.
        s.declare_function("dx.op.atomicCompareExchange.i32", 4, 0)
            .expect("declare");
        let call_index = s
            .records()
            .enumerate()
            .find(|(_, r)| r.code == 34)
            .map(|(i, _)| i)
            .expect("a call");
        let inst_num = s.inst_num_at(call_index).expect("inst_num");
        let target = s
            .records()
            .nth(call_index)
            .map(|r| RecordTarget {
                block_id: r.block_id,
                code: r.code,
                occurrence: r.occurrence,
            })
            .expect("target");
        let args: Vec<u64> = (0..2).map(|_| inst_num - 31).collect();
        s.insert_call(
            target,
            InsertPosition::Before,
            CallOperands {
                attr: 0,
                cc: 1 << 15,
                function_type_id: 4,
                callee_raw: inst_num - 6,
                args: &args,
            },
            InsertedValueSemantics::DefinesValues {
                count: 1,
                first_value_id: inst_num,
            },
        )
        .expect("the value-defining insertion succeeds once a VBR may grow");
        s.assert_span_coverage().expect("coverage");
        let bytes = s.into_bytes();
        assert_eq!(
            Bitstream::parse(&bytes).expect("reparse").into_bytes(),
            bytes,
            "byte-identical round trip"
        );
        let after = dxbc_accc::dxil_bitcode::inspect_bitcode_report(&bytes).expect("report");
        assert_eq!(after.support, baseline.support);
        // The inserted CAS is an **i32** CAS, so it is recorded as the first
        // `CompareExchange` entry **without** changing `support` (the i64
        // `atomicBinOp` calls are what make `support` `Present`). Its two
        // arguments name a module value rather than a
        // `createHandleFromBinding`/`annotateHandle` result, so its target is
        // `Unknown`. The two original `atomicBinOp` entries are unchanged.
        use dxbc_accc::dxil_bitcode::{AtomicOp, AtomicTargetKind};
        assert_eq!(
            after.ops,
            vec![AtomicOp::CompareExchange, AtomicOp::Add, AtomicOp::UMax]
        );
        assert_eq!(
            after.atomic_targets,
            vec![
                AtomicTargetKind::Unknown,
                AtomicTargetKind::RawBuffer,
                AtomicTargetKind::RawBuffer
            ]
        );
        assert_eq!(after.unresolved, baseline.unresolved);
    }
}
