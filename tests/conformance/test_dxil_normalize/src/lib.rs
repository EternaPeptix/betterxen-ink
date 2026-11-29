// M3-F1: conformance coverage for the DXIL lowerings.
//
// A lowering which does nothing cannot pass this fixture. Every check
// re-derives its expectation from the fixture's own bytes or from the
// measured `lock64.cap1024` shape, never from the crate's own output
// (AGENTS.md §5).
//
// The fixture is a **native ARM64** Rust test binary: it links the
// `dxil-wave32` and `dxil-atomic64` crates and feeds them synthetic
// `DXBC` containers built from the committed LLVM bitcode fixtures.
// It does **not** run under CrossOver: the lowering is structural
// only, and running the lowered pipeline requires a D3DMetal host.

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use dxil_atomic64::{AtomicOp, AtomicTarget, LockPlan, Lowering, plan_lowering};
    use dxil_wave32::{Lowered, lower_wave64_to_32};

    /// Read a committed LLVM bitcode fixture.
    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../shader-transpiler/crates/dxbc-accc/tests/fixtures")
            .join(format!("{name}.bc"));
        fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    /// Build a minimal `DXBC` container with a `PSV0` chunk and a `DXIL` chunk.
    fn container_with_psv0_and_dxil(lanes_min: u32, lanes_max: u32, dxil: &[u8]) -> Vec<u8> {
        let psv0_size = 4 + 16 + 8; // size field + stage info + wave lanes
        let chunk_count = 2u32;
        let table_end = 32 + (chunk_count as usize) * 4;
        let psv0_offset = table_end;
        let dxil_offset = psv0_offset + 8 + psv0_size;
        let total = dxil_offset + 8 + dxil.len();

        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(total as u32).to_le_bytes());
        bytes.extend_from_slice(&chunk_count.to_le_bytes());
        bytes.extend_from_slice(&(psv0_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&(dxil_offset as u32).to_le_bytes());

        // PSV0
        bytes.extend_from_slice(b"PSV0");
        bytes.extend_from_slice(&(psv0_size as u32).to_le_bytes());
        let mut psv0 = vec![0u8; psv0_size];
        psv0[4 + 16..4 + 16 + 4].copy_from_slice(&lanes_min.to_le_bytes());
        psv0[4 + 16 + 4..4 + 16 + 8].copy_from_slice(&lanes_max.to_le_bytes());
        bytes.extend_from_slice(&psv0);

        // DXIL
        bytes.extend_from_slice(b"DXIL");
        bytes.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        bytes.extend_from_slice(dxil);

        bytes
    }

    /// Build a minimal `DXBC` container with only a `DXIL` chunk.
    fn container_with_dxil(dxil: &[u8]) -> Vec<u8> {
        let chunk_count = 1u32;
        let table_end = 32 + (chunk_count as usize) * 4;
        let dxil_offset = table_end;
        let total = dxil_offset + 8 + dxil.len();

        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(b"DXBC");
        bytes.extend_from_slice(&[0u8; 16]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(total as u32).to_le_bytes());
        bytes.extend_from_slice(&chunk_count.to_le_bytes());
        bytes.extend_from_slice(&(dxil_offset as u32).to_le_bytes());
        bytes.extend_from_slice(b"DXIL");
        bytes.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        bytes.extend_from_slice(dxil);
        bytes
    }

    fn read_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn wave64_lowering_rewrites_psv0_to_32() {
        // `none.bc` is a real clang-emitted module with no wave intrinsics, so
        // subset S0 may lower it. `dxc_wave64_lanes` is NOT usable here: it
        // really does use WaveGetLaneIndex and friends.
        let dxil = fixture("none");
        let bytes = container_with_psv0_and_dxil(64, 64, &dxil);
        match lower_wave64_to_32(&bytes) {
            Lowered::Lowered(lowered) => {
                // Re-derive the expectation from the fixture's own layout:
                // the PSV0 chunk starts at `psv0_offset`, and the wave-lane
                // fields are at `4 + 16` within its payload.
                let psv0_offset = 32 + 2 * 4;
                let payload_start = psv0_offset + 8;
                assert_eq!(read_u32(&lowered, payload_start + 4 + 16), 32);
                assert_eq!(read_u32(&lowered, payload_start + 4 + 16 + 4), 32);
            }
            other => panic!("expected Lowered, got {other}"),
        }
    }

    #[test]
    fn wave64_lowering_does_not_change_bitcode() {
        let dxil = fixture("none");
        let bytes = container_with_psv0_and_dxil(64, 64, &dxil);
        match lower_wave64_to_32(&bytes) {
            Lowered::Lowered(lowered) => {
                // The DXIL chunk payload must be byte-identical: subset S0
                // only rewrites PSV0.
                let psv0_size = 4 + 16 + 8;
                let dxil_offset = 32 + 2 * 4 + 8 + psv0_size;
                let original_dxil = &bytes[dxil_offset + 8..];
                let lowered_dxil = &lowered[dxil_offset + 8..];
                assert_eq!(original_dxil, lowered_dxil);
            }
            other => panic!("expected Lowered, got {other}"),
        }
    }

    #[test]
    fn wave64_with_wave_ops_is_refused() {
        // `dxc_wave64_lanes.bc` uses WaveGetLaneCount, WaveGetLaneIndex and
        // WaveReadLaneFirst. Its string table does NOT hold those names as
        // plain bytes, which is why the reader must resolve declarations
        // rather than scan for ASCII: an ASCII scan reported "no wave
        // operations" here and would have lowered a wave-dependent kernel.
        let dxil = fixture("dxc_wave64_lanes");
        let bytes = container_with_psv0_and_dxil(64, 64, &dxil);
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
    fn atomic64_raw_buffer_add_produces_lock_plan() {
        let dxil = fixture("a64");
        let bytes = container_with_dxil(&dxil);
        match plan_lowering(&bytes, AtomicOp::Add, AtomicTarget::RawBuffer, 1024) {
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
    fn atomic64_typed_uav_is_refused() {
        let dxil = fixture("a64");
        let bytes = container_with_dxil(&dxil);
        match plan_lowering(&bytes, AtomicOp::Add, AtomicTarget::TypedUav, 1024) {
            Lowering::Unsupported(reason) => {
                assert!(reason.contains("typed UAV"), "{reason}");
            }
            other => panic!("expected Unsupported, got {other}"),
        }
    }

    #[test]
    fn atomic64_non_exact_operations_are_refused() {
        for op in [
            AtomicOp::Min,
            AtomicOp::And,
            AtomicOp::Or,
            AtomicOp::Xor,
            AtomicOp::CompareStore,
            AtomicOp::Exchange,
        ] {
            let dxil = fixture("a64");
            let bytes = container_with_dxil(&dxil);
            match plan_lowering(&bytes, op, AtomicTarget::RawBuffer, 1024) {
                Lowering::Unsupported(reason) => {
                    assert!(reason.contains("does not split exactly"), "{op}: {reason}");
                }
                other => panic!("{op}: expected Unsupported, got {other}"),
            }
        }
    }

    #[test]
    fn do_nothing_lowering_would_fail() {
        // If `lower_wave64_to_32` returned the input unchanged when it
        // should have lowered, the PSV0 wave-lane fields would still be
        // 64/64. This test pins that: it asserts the fields are 32/32
        // after lowering, so a do-nothing implementation fails.
        let dxil = fixture("none");
        let bytes = container_with_psv0_and_dxil(64, 64, &dxil);
        match lower_wave64_to_32(&bytes) {
            Lowered::Lowered(lowered) => {
                let psv0_offset = 32 + 2 * 4;
                let payload_start = psv0_offset + 8;
                let lanes_min = read_u32(&lowered, payload_start + 4 + 16);
                let lanes_max = read_u32(&lowered, payload_start + 4 + 16 + 4);
                assert_eq!(lanes_min, 32, "a do-nothing lowering would leave 64");
                assert_eq!(lanes_max, 32, "a do-nothing lowering would leave 64");
            }
            other => panic!("expected Lowered, got {other}"),
        }
    }

    #[test]
    fn lock_plan_display_names_the_measured_cap() {
        let plan = LockPlan::new(AtomicOp::Add, AtomicTarget::RawBuffer, 1024);
        let text = plan.to_string();
        assert!(text.contains("InterlockedAdd"), "{text}");
        assert!(text.contains("raw buffer"), "{text}");
        assert!(text.contains("1024"), "{text}");
    }
}
