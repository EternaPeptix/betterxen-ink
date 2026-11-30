#pragma once

/*
 * Where a pipeline's wave-size constraint comes from, and what the gate does with it.
 *
 * A `[WaveSize(64)]` shader must be refused at PSO creation (#591): D3DMetal creates such a
 * pipeline and never runs it, so `S_OK` would leave the caller with a silent no-op. The gate
 * reads the constraint from a `PSV0` chunk in the bytecode it classifies.
 *
 * M3-D2 translation breaks that link. `console_prepare_pair` replaces an ACCC-only console
 * shader with DXIL compiled from `gfx10-translate`'s HLSL, and that DXIL carries **no `PSV0`**
 * -- the translator emits none. So the compiled container has no wave constraint to read, and
 * a wide-wave console pipeline would pass where the original was refused.
 *
 * The constraint still exists: a console container is a `DXBC` file, and it may carry a `PSV0`
 * chunk of its own. That chunk belongs to the **origin pipeline**, not to the compiled bytes, so
 * it is carried as a **value** from the original container to the gate rather than re-injected
 * as a synthetic chunk. Carrying the value keeps the gate's `has_lanes`/`lanes_min`/`lanes_max`
 * model exactly as it is, and cannot produce a `PSV0` whose stage union contradicts the
 * resources of the shader it is attached to.
 *
 * This header is deliberately free of Windows headers, so the merge decision is testable on the
 * build host without a device.
 */

#include <cstdint>

/* The wave lanes an origin console container declared, if it declared any. */
struct BxCarriedWaveLanes {
    bool known = false;
    uint32_t min = 0;
    uint32_t max = 0;
};

/* A stage's effective wave lanes, and whether they came from the bytecode or were carried. */
struct BxWaveLanes {
    bool has_lanes = false;
    uint32_t lanes_min = 0;
    uint32_t lanes_max = 0;
    /* True when the bytecode carried no `PSV0` and the value came from the origin container. */
    bool carried = false;
};

/*
 * The lanes a stage is gated on: the bytecode's own `PSV0` when it has one, otherwise the
 * origin container's carried value.
 *
 * The bytecode **always wins** when it declares lanes, so the DXIL path (#591) is unchanged and
 * a compiled shader that one day carries its own `PSV0` needs no change here. `carried` is set
 * only on the fallback, so the log can say which it used.
 */
inline BxWaveLanes bx_effective_wave_lanes(bool has_lanes, uint32_t lanes_min, uint32_t lanes_max,
                                           const BxCarriedWaveLanes* carried) {
    if (has_lanes) return BxWaveLanes{true, lanes_min, lanes_max, false};
    if (carried && carried->known) return BxWaveLanes{true, carried->min, carried->max, true};
    return BxWaveLanes{};
}

/* `[WaveSize(64)]` and wider. Unknown lanes (`!has_lanes`) are **not** wide: see the note in
 * `console_shaders.h` about containers that carry no `PSV0`. */
inline bool bx_wave_wider_than_32(const BxWaveLanes& lanes) {
    return lanes.has_lanes && lanes.lanes_min > 32;
}
