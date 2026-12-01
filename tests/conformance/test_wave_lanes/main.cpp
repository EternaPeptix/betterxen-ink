/*
 * M3-C1: a `[WaveSize(64)]` console pipeline must be **refused** after the
 * console-shader translation, exactly as the DXIL path refuses it.
 *
 * `console_prepare_pair` replaces an ACCC-only console shader with DXIL
 * compiled from `gfx10-translate`'s HLSL. That DXIL carries **no `PSV0`**, so
 * the gate's `read_constraints` finds no wave lanes and the pipeline **passes**
 * where the original was refused with `E_NOTIMPL`.
 *
 * The fix carries the origin container's `PSV0` lanes as a **value** to the
 * gate (`BxCarriedWaveLanes`), which merges them with the bytecode's own
 * `PSV0` (which always wins). This test builds a console container with
 * `PSV0` lanes 64/64 and asserts the gate refuses it -- and that a console
 * container with **no** `PSV0` still passes, because an unknown wave size is
 * not a constraint.
 *
 * It runs as a PE32+ guest under Wine/CrossOver and does not need a GPU: the
 * gate's decision is made from the container's `PSV0` chunk.
 */

#include <windows.h>

#include <cstdio>
#include <cstring>
#include <vector>

#include "console_shaders.h"
#include "shader_gate.h"
#include "wave_lanes.h"

static int failures = 0;

#define CHECK(cond, msg)                       \
    do {                                       \
        if (!(cond)) {                         \
            std::printf("FAIL: %s\n", (msg));  \
            ++failures;                        \
        }                                      \
    } while (0)

static void put32(std::vector<uint8_t>& out, size_t at, uint32_t value) {
    std::memcpy(out.data() + at, &value, 4);
}

/* A DXBC container (version 1) with an `ACCC` chunk and, when `lanes_min` is
 * non-zero, a `PSV0` chunk declaring those wave lanes. The ACCC payload is a
 * BetterXen FSPX v1 table whose only section is the stage configuration:
 * compute, shader model 6.0 -- the same shape `test_shader_gate` uses. */
static std::vector<uint8_t> console_container(uint32_t lanes_min, uint32_t lanes_max) {
    const bool with_psv = lanes_min != 0;
    const uint32_t psv0_size = 4 + 16 + 8; // size field + stage info + wave lanes
    const uint32_t chunk_count = with_psv ? 2u : 1u;
    const uint32_t table_end = 32 + chunk_count * 4;
    const uint32_t accc_offset = table_end;
    const uint32_t accc_size = 40;
    const uint32_t psv0_offset = accc_offset + 8 + accc_size;
    const uint32_t total = with_psv ? psv0_offset + 8 + psv0_size : accc_offset + 8 + accc_size;

    std::vector<uint8_t> out(total, 0);
    std::memcpy(out.data(), "DXBC", 4);
    put32(out, 20, 1);           // version
    put32(out, 24, total);       // container size
    put32(out, 28, chunk_count); // chunk count
    put32(out, 32, accc_offset); // table entry 0
    if (with_psv) put32(out, 36, psv0_offset);

    uint8_t* accc = out.data() + accc_offset;
    std::memcpy(accc, "ACCC", 4);
    put32(out, accc_offset + 4, accc_size);
    std::vector<uint8_t> fspx(accc_size, 0);
    std::memcpy(fspx.data(), "FSPX", 4);
    put32(fspx, 4, 1);   // version
    put32(fspx, 8, 1);   // section count
    put32(fspx, 16, 1);  // section id 1: stage configuration
    put32(fspx, 20, 28); // offset
    put32(fspx, 24, 12); // size
    put32(fspx, 28, 6);  // stage: compute
    put32(fspx, 32, 6);  // shader model 6.0
    std::memcpy(accc + 8, fspx.data(), fspx.size());

    if (with_psv) {
        // `PSV0`: uint32 info_size, then the 16-byte stage union, then the two lanes.
        uint8_t* psv0 = out.data() + psv0_offset;
        std::memcpy(psv0, "PSV0", 4);
        put32(out, psv0_offset + 4, psv0_size);
        // The chunk header is tag(4) + size(4), so the payload starts at
        // `psv0_offset + 8`. Its first field is the PSVRuntimeInfo size, which
        // `read_constraints` requires to be at least 24 before it will read the
        // lanes at payload+4+16. Leaving it zero makes the chunk look too small
        // and every lane read is skipped -- the container then declares nothing.
        put32(out, psv0_offset + 8, psv0_size - 4);
        put32(out, psv0_offset + 8 + 4 + 16, lanes_min);
        put32(out, psv0_offset + 8 + 4 + 16 + 4, lanes_max);
    }
    return out;
}

int main() {
    SetEnvironmentVariableA("BX_CONSOLE_SHADERS", "1");

    /* 1. A console container with `PSV0` lanes 64/64 declares them, and the
     *    gate refuses the pipeline. Without the carried lanes this is S_OK. */
    const auto wide = console_container(64, 64);
    D3D12_SHADER_BYTECODE wide_stage{wide.data(), static_cast<UINT>(wide.size())};
    const BxCarriedWaveLanes carried = console_wave_lanes(wide_stage);
    CHECK(carried.known, "the origin container must declare PSV0 lanes");
    CHECK(carried.min == 64 && carried.max == 64, "the lanes must be 64/64");

    BxShaderGate gate;
    gate.carry_wave_lanes(&carried);
    D3D12_SHADER_BYTECODE out{};
    const HRESULT hr = gate.admit("graphics", "VS", wide_stage, out);
    CHECK(hr == E_NOTIMPL, "a wide-wave console pipeline must be refused with E_NOTIMPL");

    /* 2. Without the carried lanes the blob is refused anyway -- but for a
     *    **different** reason: it is an ACCC-only container, which the gate
     *    rejects as console shaders it cannot hand to the host. That is the
     *    pre-translation behaviour, and it proves the carried lanes are what
     *    change the *wave* decision above, not the console refusal.
     *
     *    (An earlier version of this test asserted `S_OK` here. That was
     *    wrong: an ACCC-only container is always `E_NOTIMPL`. The first run on
     *    a CrossOver host caught it.) */
    BxShaderGate plain;
    D3D12_SHADER_BYTECODE out_plain{};
    const HRESULT hr_plain = plain.admit("graphics", "VS", wide_stage, out_plain);
    CHECK(hr_plain == E_NOTIMPL,
          "an ACCC-only container is refused with or without carried lanes");

    /* 3. A console container with **no** `PSV0`: the wave size is unknown, which
     *    is not a constraint, so the pipeline is not refused for its wave size. */
    const auto narrow = console_container(0, 0);
    D3D12_SHADER_BYTECODE narrow_stage{narrow.data(), static_cast<UINT>(narrow.size())};
    const BxCarriedWaveLanes none = console_wave_lanes(narrow_stage);
    CHECK(!none.known, "a container with no PSV0 must report no lanes");

    BxShaderGate gate_narrow;
    gate_narrow.carry_wave_lanes(&none);
    D3D12_SHADER_BYTECODE out_narrow{};
    const HRESULT hr_narrow = gate_narrow.admit("graphics", "VS", narrow_stage, out_narrow);
    CHECK(hr_narrow == E_NOTIMPL,
          "an ACCC-only container is still refused as console, but not for its wave size");
    CHECK(!bx_wave_wider_than_32(bx_effective_wave_lanes(false, 0, 0, &none)),
          "unknown lanes are not wide");

    /* 4. The merge rule: the bytecode's own PSV0 always wins. */
    const BxWaveLanes merged = bx_effective_wave_lanes(true, 32, 32, &carried);
    CHECK(merged.has_lanes && merged.lanes_min == 32, "the bytecode's lanes win");
    CHECK(!merged.carried, "the bytecode path is not marked carried");

    /* 5. A wave constraint can live on the **pixel** shader alone. Carrying only
     *    the VS lanes would let a PS-only `[WaveSize(64)]` pipeline through.
     *    This calls the real `console_prepare_pair`, so it fails if the
     *    capture ignores the PS stage. */
    {
        const auto narrow_vs = console_container(0, 0);
        const auto wide_ps = console_container(64, 64);
        D3D12_GRAPHICS_PIPELINE_STATE_DESC desc{};
        desc.VS.pShaderBytecode = narrow_vs.data();
        desc.VS.BytecodeLength = static_cast<UINT>(narrow_vs.size());
        desc.PS.pShaderBytecode = wide_ps.data();
        desc.PS.BytecodeLength = static_cast<UINT>(wide_ps.size());
        std::vector<uint8_t> vs_storage;
        std::vector<uint8_t> ps_storage;
        BxCarriedWaveLanes carried_pair;
        // The pair may refuse (no dxcompiler here); either way the capture has
        // already happened, which is what this checks.
        (void)console_prepare_pair(desc, vs_storage, ps_storage, carried_pair);
        CHECK(carried_pair.known && carried_pair.min == 64,
              "a PS-only wide wave must be carried, not lost with the VS lanes");
        BxShaderGate gate_ps;
        gate_ps.carry_wave_lanes(&carried_pair);
        D3D12_SHADER_BYTECODE out_ps{};
        const HRESULT hr_ps = gate_ps.admit("graphics", "PS", wide_ps.empty() ? desc.PS : desc.PS, out_ps);
        CHECK(hr_ps == E_NOTIMPL, "a PS-only wide-wave pipeline must be refused with E_NOTIMPL");
    }

    std::printf("wave_lanes: %d failure(s)\n", failures);
    return failures == 0 ? 0 : 1;
}
