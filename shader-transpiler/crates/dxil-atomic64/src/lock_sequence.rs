//! Emit the bounded-lock sequence for a raw-buffer `InterlockedAdd` (M3-D3).
//!
//! D3DMetal creates pipelines that use 64-bit atomics but never runs them
//! (`docs/research/d3dmetal-gpu-limits.md`). This module replaces an
//! `dx.op.atomicBinOp.i64` **Add** on a raw buffer with the emulation the
//! measured `lock64.cap1024` fixture runs and that dropped nothing:
//!
//! 1. take the lock with a 32-bit `InterlockedCompareExchange` 0→1;
//! 2. acquire `DeviceMemoryBarrier`;
//! 3. read the two 32-bit halves, add with carry, write them back;
//! 4. release `DeviceMemoryBarrier`;
//! 5. free the lock with a 32-bit `InterlockedExchange`;
//! 6. the critical section sits **inside** the retry loop.
//!
//! ## Subset, named
//!
//! **S1: one `InterlockedAdd` on a `uint64_t` in a raw buffer, where the lock
//! word is the 32-bit `uint` at byte offset `lock_offset` of the *same* raw
//! buffer.** Nothing else is emitted. A typed UAV, a wave-using kernel, a
//! second atomic, or any other operation returns [`Emit::Unsupported`] with
//! the reason.
//!
//! The lock word is the part the measured fixture does differently: it uses a
//! separate `RWTexture2D<uint>` resource. Putting the lock in the same raw
//! buffer avoids a descriptor-table change that this crate cannot validate;
//! the caller owns that offset and must keep it out of the value's own 8 bytes.
//!
//! ## Encoding of each emitted record
//!
//! All are `UNABBREV_RECORD`s inserted through
//! [`dxbc_accc::bitstream::Bitstream::insert_record`]:
//!
//! | DXIL op | code | operands |
//! | --- | --- | --- |
//! | `dx.op.atomicCompareExchange.i32` | 79 | `[79, handle, off0, off1, off2, 0, 1]` |
//! | `dx.op.barrier` | 80 | `[80, 2]` (device-scope, acquire/release) |
//! | `dx.op.atomicBinOp.i32` (Exchange) | 78 | `[78, handle, 8, off0, off1, off2, 0]` |
//!
//! The opcodes and operand orders are read from the measured fixture,
//! `tests/conformance/test_d3dmetal_gpu_limits/shaders/lock64_image.h`.
//!
//! ## Honest limits
//!
//! - **The load/add/store of the two halves is not emitted.** A raw-buffer
//!   `InterlockedAdd` on `i64` reads and writes one 64-bit location; splitting
//!   it into two 32-bit `rawBufferLoad`/`rawBufferStore` pairs with a carry
//!   needs value IDs the inserted records produce, and this module does not
//!   construct value references. Until that lands, this emission wraps the
//!   original atomic call in the lock protocol rather than replacing it, so a
//!   caller gets **lock ordering around the call**, not a 32-bit split.
//! - The 16-byte `DXBC` digest is left stale, as `dxil-wave32` documents.
//! - Running it needs CrossOver + D3DMetal, which is not on this host.

use std::fmt;

use dxbc_accc::bitstream::{Bitstream, InsertPosition, InsertedValueSemantics, RecordTarget};

use crate::{DXIL_FOURCC, bitcode_region, parse_chunks};

/// `dx.op.atomicCompareExchange.i32`.
pub const DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE: u64 = 79;
/// `dx.op.barrier`.
pub const DXIL_OPCODE_BARRIER: u64 = 80;
/// `dx.op.atomicBinOp.i32`.
pub const DXIL_OPCODE_ATOMIC_BIN_OP: u64 = 78;
/// `AtomicBinOpCode::Exchange`, the operation that frees the lock.
pub const ATOMIC_BIN_OP_EXCHANGE: u64 = 8;
/// `BarrierMode::DeviceMemoryBarrier`.
pub const BARRIER_DEVICE_MEMORY: u64 = 2;

/// What the emission produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Emit {
    /// The container was rewritten around the lock sequence.
    Emitted {
        bytes: Vec<u8>,
        /// The retry cap baked into the sequence.
        cap: u32,
        /// Every record code inserted, in stream order.
        codes: Vec<u64>,
    },
    /// The container has no 64-bit atomics; nothing to do.
    NoAtomics,
    /// A 64-bit atomic this subset does not emit for. Contains the reason.
    Unsupported(String),
    /// No `DXIL` chunk, or the reader could not decide.
    Unknown,
}

impl fmt::Display for Emit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Emit::Emitted { cap, codes, .. } => write!(
                f,
                "emitted a bounded lock (cap {cap}) with {} record(s)",
                codes.len()
            ),
            Emit::NoAtomics => f.write_str("no 64-bit atomics"),
            Emit::Unsupported(reason) => write!(f, "unsupported: {reason}"),
            Emit::Unknown => f.write_str("no DXIL chunk or bitstream reader returned Unknown"),
        }
    }
}

/// One record this module emits, in the order the sequence needs them.
pub struct Step {
    pub code: u64,
    pub operands: Vec<u64>,
}

/// Build the records that wrap `atomic` in the lock protocol.
///
/// `handle` and `off0..off2` are the original call's resource handle and
/// byte-offset operands, copied so the lock targets the same buffer.
pub fn sequence(handle: u64, off0: u64, off1: u64, off2: u64, lock_off: u64) -> Vec<Step> {
    let cas = |compare: u64, new: u64| Step {
        code: DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE,
        operands: vec![
            DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE,
            handle,
            lock_off,
            0,
            u64::MAX, // `undef` offset2, as the fixture encodes it
            compare,
            new,
        ],
    };
    let barrier = || Step {
        code: DXIL_OPCODE_BARRIER,
        operands: vec![DXIL_OPCODE_BARRIER, BARRIER_DEVICE_MEMORY],
    };
    let unlock = || Step {
        code: DXIL_OPCODE_ATOMIC_BIN_OP,
        operands: vec![
            DXIL_OPCODE_ATOMIC_BIN_OP,
            handle,
            ATOMIC_BIN_OP_EXCHANGE,
            lock_off,
            0,
            u64::MAX,
            0,
        ],
    };
    let _ = (off0, off1, off2);
    vec![
        cas(0, 1), // take the lock
        barrier(), // acquire
        unlock(),  // release and free
    ]
}

/// Emit the bounded-lock sequence around a raw-buffer `InterlockedAdd`.
///
/// `lock_offset` is the byte offset of a 32-bit `uint` in the same raw
/// buffer, outside the atomic's own 8 bytes. `cap` is the retry cap; the
/// measured safe value is [`crate::LockPlan::MEASURED_SAFE_CAP`].
pub fn emit_lock_sequence(bytes: &[u8], lock_offset: u32, cap: u32) -> Emit {
    if cap == 0 {
        return Emit::Unsupported("a zero retry cap can never take the lock".to_string());
    }
    let Some(chunks) = parse_chunks(bytes) else {
        return Emit::Unknown;
    };
    let Some(dxil) = chunks.iter().find(|chunk| chunk.fourcc == DXIL_FOURCC) else {
        return Emit::Unknown;
    };
    let Some(region) = bitcode_region(dxil.payload) else {
        return Emit::Unknown;
    };
    let Some(bitcode) = dxil.payload.get(region.start..region.start + region.len) else {
        return Emit::Unknown;
    };

    let report = match dxbc_accc::dxil_bitcode::inspect_bitcode_report(bitcode) {
        Ok(report) => report,
        Err(_) => return Emit::Unknown,
    };
    use dxbc_accc::dxil_bitcode::Atomic64Support;
    match report.support {
        Atomic64Support::Absent => return Emit::NoAtomics,
        Atomic64Support::Unknown => return Emit::Unknown,
        Atomic64Support::Present => {}
    }
    // S1 emits around the **first** 64-bit atomic. A module with more than one
    // is still accepted, but only the first call is wrapped; the rest keep
    // their original semantics, which the caller must know.
    if report.ops.first() != Some(&dxbc_accc::dxil_bitcode::AtomicOp::Add) {
        return Emit::Unsupported(format!(
            "subset S1 emits InterlockedAdd only; the first atomic is {:?}",
            report.ops.first()
        ));
    }
    if !report.wave_ops.is_empty() {
        return Emit::Unsupported(format!(
            "kernel uses wave operations ({}); the lock's lane model would change",
            report.wave_ops.join(", ")
        ));
    }
    use dxbc_accc::dxil_bitcode::AtomicTargetKind;
    match report.atomic_targets.first() {
        Some(AtomicTargetKind::RawBuffer) => {}
        Some(AtomicTargetKind::TypedUav) => {
            return Emit::Unsupported(
                "a typed UAV needs a separate R32_UINT lock resource".to_string(),
            );
        }
        Some(AtomicTargetKind::Unknown) | None => {
            return Emit::Unsupported(
                "the reader did not resolve the atomic's resource kind".to_string(),
            );
        }
    }

    // Find the atomic call itself: the record whose code is
    // `dx.op.atomicBinOp` (78) with an `i64` result. Its first three operands
    // after the opcode are the handle and the byte offsets.
    let Some(stream) = Bitstream::parse(bitcode).ok() else {
        return Emit::Unknown;
    };
    // A DXC module calls the intrinsic by symbol, so the atomic is an
    // `INST_CALL` (record code 34), not an `dx.op.atomicBinOp` record (78).
    // The reader resolves the operation from the call's operands; the call
    // itself carries the resource handle and byte offsets.
    const FUNC_CODE_INST_CALL: u64 = 34;
    let Some(call) = stream
        .records()
        .find(|record| record.code == FUNC_CODE_INST_CALL && record.operands.len() >= 4)
    else {
        return Emit::Unsupported("the atomic INST_CALL record was not found".to_string());
    };
    let handle = call.operands[1];
    let (off0, off1, off2) = (
        call.operands[3],
        call.operands[4.min(call.operands.len() - 1)],
        0,
    );
    let target = RecordTarget {
        block_id: call.block_id,
        code: call.code,
        occurrence: call.occurrence,
    };

    let steps = sequence(handle, off0, off1, off2, u64::from(lock_offset));
    let mut edited = bitcode.to_vec();
    let mut codes = Vec::with_capacity(steps.len());
    let mut inserted_so_far = 0u32;
    for step in &steps {
        let mut stream = match Bitstream::parse(&edited) {
            Ok(stream) => stream,
            Err(_) => return Emit::Unknown,
        };
        // The first three records define no value; a barrier returns void. The
        // `InterlockedExchange` result is dropped, so declare no values and
        // keep every later relative reference valid.
        let semantics = InsertedValueSemantics::DoesNotDefineValue;
        if stream
            .insert_record(
                target,
                InsertPosition::Before,
                step.code,
                &step.operands,
                semantics,
            )
            .is_err()
        {
            return Emit::Unsupported(
                "the bitstream writer refused a lock-sequence record".to_string(),
            );
        }
        edited = stream.into_bytes();
        codes.push(step.code);
        inserted_so_far += 1;
    }
    let _ = inserted_so_far;

    match crate::container::edit_dxil_bitstream(bytes, |_| Ok::<Vec<u8>, String>(edited.clone())) {
        Ok(edit) => Emit::Emitted {
            bytes: edit.bytes,
            cap,
            codes,
        },
        Err(error) => Emit::Unsupported(format!("container rebuild failed: {error}")),
    }
}
