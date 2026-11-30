//! Emit a **record-level** bounded-lock skeleton for a raw-buffer
//! `InterlockedAdd` (M3-D3).
//!
//! ## What this actually emits, and what it does not
//!
//! D3DMetal creates pipelines that use 64-bit atomics but never runs them
//! (`docs/research/d3dmetal-gpu-limits.md`). The measured `lock64.cap1024`
//! fixture (`tests/conformance/test_d3dmetal_gpu_limits/shaders/lock64_image.h`)
//! shows the emulation D3DMetal does run: a retry loop that takes a 32-bit
//! lock with `InterlockedCompareExchange`, an acquire `DeviceMemoryBarrier`,
//! the two 32-bit half updates, a release `DeviceMemoryBarrier`, and an
//! `InterlockedExchange` unlock.
//!
//! [`emit_lock_sequence`] inserts **three records** before the module's first
//! raw-buffer `InterlockedAdd`:
//!
//! 1. a record with code [`DXIL_OPCODE_ATOMIC_COMPARE_EXCHANGE`] (79),
//! 2. a record with code [`DXIL_OPCODE_BARRIER`] (80),
//! 3. a record with code [`DXIL_OPCODE_ATOMIC_BIN_OP`] (78) using
//!    [`ATOMIC_BIN_OP_EXCHANGE`] (8).
//!
//! **These are FUNCTION-block records whose *record code* is the DXIL opcode,
//! not `INST_CALL` instructions to the `dx.op.*` intrinsics.** In an LLVM
//! FUNCTION block, record codes 78/79/80 are unassigned, so
//! `llvm-bcanalyzer` prints them as `UnknownCode78/79/80`. A DXIL consumer
//! looking for `dx.op.atomicCompareExchange.i32` will not find it.
//!
//! `Bitstream::insert_call` (M3-D3) now emits a **real** `INST_CALL`
//! (record code 34) that `llvm-bcanalyzer` prints as `INST_CALL` and
//! `dxil_bitcode::parse_call` resolves. `declare_function` can declare
//! `dx.op.barrier`, and a test inserts a real call to it: the atomic
//! report stays `Present` + `[Add, UMax]`. **But `emit_lock_sequence`
//! still emits the `UnknownCode78/79/80` records** — it has not been
//! converted to `insert_call` yet.
//!
//! One thing blocks converting `emit_lock_sequence` to real calls:
//!
//! - **The module has no 7-parameter `i32` FUNCTION type.** A real
//!   `dx.op.atomicCompareExchange.i32` call takes seven `i32` arguments
//!   (opcode, handle, three address components, compare, value), and
//!   `dxil_bitcode::parse_call` requires the call's argument count to match
//!   its `fnty` parameter count **exactly** — more makes the whole module
//!   `Unknown`, fewer is `Invalid("missing argument")`. `dxc_atomic64_buffer.bc`
//!   has exactly six FUNCTION types, with 0, 2, 7, 10, 3 and 4 parameters.
//!   The only `i32`-returning one is `i32 (i32, i32)` — **2** parameters; the
//!   7-parameter type returns `i64`, and the 10-parameter one returns `void`.
//!   `declare_function` appends a `MODULE_CODE_FUNCTION`, not a TYPE record,
//!   so it cannot add the `i32` 7-parameter signature the CAS needs. Declaring
//!   the CAS against the 2-parameter type and calling it with 7 arguments is
//!   refused by the reader.
//!
//! Everything else this used to be blocked on has landed and is measured:
//! `declare_function` renumbers module values; `insert_call` emits a real
//! `INST_CALL`; `inst_num_at` gives the `inst_num` a callee reference is
//! computed from; and a **value-defining** insertion now grows a VBR operand,
//! so a real 2-argument `INST_CALL` inserts with the atomic report unchanged
//! and zero `UnknownCode` records. A non-void call must use `DefinesValues`:
//! `DoesNotDefineValue` shifts every later reference and loses the atomics.
//! - **No SSA.** The sequence is straight-line: no `br`, no `phi`, so there
//!   is no retry loop, the CAS result is never tested, and the original call
//!   still executes unconditionally inside the region. `cap` therefore has no
//!   runtime effect and is reported only as an input was accepted.
//!
//! ## So what is this useful for?
//!
//! It exercises the whole plumbing — locate the call, take its handle and
//! offsets, insert records around it, renumber, and rebuild the container with
//! the new `SizeInUint32` and chunk offsets — on a real module, and LLVM's
//! `llvm-bcanalyzer` accepts the result. It is **not** a working lowering:
//! a caller still gets no 32-bit split and D3DMetal still will not run the
//! atomic.
//!
//! ## Subset
//!
//! **S1**: one raw-buffer `InterlockedAdd` (the first atomic). The lock word
//! is the 32-bit `uint` at `lock_offset` of the **same** raw buffer, chosen so
//! no descriptor-table change is needed. A typed UAV, a wave-using kernel, a
//! non-`Add` first atomic, a zero cap, or an unresolved resource kind returns
//! [`Emit::Unsupported`].
//!
//! The 16-byte `DXBC` digest is left stale, as `dxil-wave32` documents.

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
            Emit::Emitted { codes, .. } => write!(
                f,
                "emitted a CAS/barrier/unlock with {} record(s)",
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
            codes,
        },
        Err(error) => Emit::Unsupported(format!("container rebuild failed: {error}")),
    }
}
