#pragma once

/*
 * M2 Shader Format Gate (#466): classifies every shader handed to Create*PipelineState through
 * bx_shader_bridge.dll (abi/include/bx_shader_bridge.h, the Windows build of dxbc-accc, #445)
 * and decides what the host device receives. See docs/adr/0008-m2-shader-format-gate.md.
 */

#include <windows.h>
#include <d3d12.h>

#include "wave_lanes.h"

#include <cstddef>
#include <cstdint>

class BxShaderGate {
public:
    BxShaderGate() = default;
    ~BxShaderGate();
    BxShaderGate(const BxShaderGate&) = delete;
    BxShaderGate& operator=(const BxShaderGate&) = delete;

    /*
     * Logs one stage's classification (`shader_gate` event) and sets `out` to the bytecode the
     * host gets: the bridge's prepared DXIL copy for DXIL and dual containers, or `in` unchanged
     * for legacy DXBC, unclassifiable input, or when the bridge is missing (logged once as
     * `shader_bridge_missing`). Returns E_NOTIMPL for an ACCC-only container, which has no
     * DXIL for D3DMetal until M3 Branch D2, with or without the bridge.
     *
     * Lifetime of `out.pShaderBytecode` is the caller's PSO call, whichever path produced it:
     * a bridge copy lives until this object is destroyed (this object is a stack local in the
     * caller and outlives the PSO call), and the **zero-copy** path -- taken when the blob is
     * already exactly `container_size`, so the bridge's truncating copy would be an identity --
     * points at `in.pShaderBytecode`, which the caller must keep alive for the PSO call anyway.
     */
    HRESULT admit(const char* pso_kind, const char* stage, const D3D12_SHADER_BYTECODE& in,
                  D3D12_SHADER_BYTECODE& out);

    /*
     * Lanes that came from the pipeline's **origin** console container, for a stage whose
     * bytecode carries no `PSV0` of its own (M3-D2). `console_prepare_pair` sets these before
     * it replaces a console shader with compiled DXIL; see `wave_lanes.h`.
     *
     * The bytecode's own `PSV0` always wins when it has one, so the DXIL path (#591) is
     * unchanged. `nullptr` or `!known` means the wave size is **unknown**, which is not a
     * constraint and is not refused.
     */
    void carry_wave_lanes(const BxCarriedWaveLanes* lanes) { carried_lanes_ = lanes; }

private:
    const BxCarriedWaveLanes* carried_lanes_ = nullptr;

    static constexpr size_t kMaxCopies = 5; /* VS, PS, DS, HS, GS */
    uint8_t* copies_[kMaxCopies] = {};
    size_t copy_sizes_[kMaxCopies] = {};
    size_t copy_count_ = 0;
};
