#pragma once

/*
 * M3-D2: console (ACCC-only) shaders to HLSL to DXIL, with a disk cache.
 *
 * A title's graphics pipeline whose vertex and pixel shaders are RDNA 2 code in a console
 * container has no DXIL for D3DMetal. When BX_CONSOLE_SHADERS=1, d3d12_xs asks this module to
 * translate the pair through bx_shader_bridge.dll (bx_shader_translate_pair), compile the two
 * HLSL sources with the public DXC from dxcompiler.dll, and hand back the DXIL. Both DLLs are
 * loaded beside d3d12_xs.dll, where build-shims.sh stages the bridge; dxcompiler.dll is the
 * GDK's, staged by bx-cli for the target build.
 *
 * The compiled DXIL is kept on disk under the FNV-1a 64 of the HLSL source, so a second run
 * pays no compile cost. The cache is a pure function of the source bytes, which is what makes
 * it testable without a device: see `console_cache_path` and `console_cache_store`.
 *
 * Everything here is off by default. With BX_CONSOLE_SHADERS unset, `console_shaders_enabled`
 * is false and CreateGraphicsPipelineState behaves exactly as it did before this module.
 */

#include <windows.h>
#include <d3d12.h>

#include "bx_log.h"
#include "wave_lanes.h"

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

/* Whether BX_CONSOLE_SHADERS=1. Read once; a title that does not set it is unaffected. */
bool console_shaders_enabled();

/*
 * Translate and compile one graphics pipeline's VS/PS pair.
 *
 * On true, `vs_dxil` and `ps_dxil` hold the compiled shader objects for the two stages, and
 * `reason` is unchanged. On false, `reason` says why (the translator's own refusal, a missing
 * dxcompiler.dll, or the compiler's diagnostic) and the outputs are unchanged.
 *
 * The caller replaces the pipeline's VS and PS bytecode with these on success and keeps the
 * originals on failure, so the existing per-stage gate still refuses console shaders exactly as
 * it does today.
 */
bool console_translate_and_compile(const D3D12_SHADER_BYTECODE& vs, const D3D12_SHADER_BYTECODE& ps,
                                   std::vector<uint8_t>& vs_dxil, std::vector<uint8_t>& ps_dxil,
                                   std::string& reason);

/*
 * The folder compiled shaders are kept in: BX_SHADER_CACHE, or %LOCALAPPDATA%\BetterXen\
 * shader-cache. Empty when neither can be made (the cache then misses on every call).
 */
const std::string& console_cache_folder();

/*
 * 64-bit FNV-1a (offset basis 0xcbf29ce484222325, prime 0x100000001b3), the
 * documented cache key. Portable: no Windows API, so a native test can measure
 * the key derivation and the stage suffix without a device.
 */
inline uint64_t console_fnv1a64(const void* data, size_t size) {
    const auto* bytes = static_cast<const uint8_t*>(data);
    uint64_t hash = 0xcbf29ce484222325ull;
    for (size_t i = 0; i < size; ++i) {
        hash = (hash ^ bytes[i]) * 0x100000001b3ull;
    }
    return hash;
}

/*
 * The cache path for `source`: `<folder>\<fnv1a64(source) as 16 lower-case hex>.<vs|ps>.dxil`,
 * or empty when there is no cache folder. `pixel` selects the stage suffix.
 *
 * This, `console_cache_read` and `console_cache_store` are the cache without a device, so a
 * host test can prove that the same source twice is a hit.
 */
std::string console_cache_path(const void* source, size_t size, bool pixel);

/* Read a cache entry. False when it is absent, unreadable, empty or implausibly large. */
bool console_cache_read(const std::string& path, std::vector<uint8_t>& out);

/*
 * Pipeline-level cache: one entry for a translated VS/PS pair, keyed by fnv1a64 over
 * both stages' HLSL and the shared layout. A pair that always travels together then
 * needs one disk read instead of two, and the entry records that the two stages were
 * compiled as one pair. Per-stage entries are still written, so a stage shared
 * between pipelines keeps its own hit. The stored form is a 24-byte header (magic
 * "BXL1", u64 vs bytes, u64 ps bytes) followed by the two DXIL blobs; like the
 * per-stage cache it is a pure function of the source bytes.
 */
std::string console_linked_cache_path(const void* vs_hlsl, size_t vs_size,
                                      const void* ps_hlsl, size_t ps_size,
                                      const void* layout, size_t layout_size);
bool console_linked_cache_read(const std::string& path, std::vector<uint8_t>& vs_out,
                               std::vector<uint8_t>& ps_out);
void console_linked_cache_store(const std::string& path, const void* vs, size_t vs_size,
                                const void* ps, size_t ps_size);

/* Write a cache entry through `<path>.<thread>.tmp` + MoveFileExA, so a reader never sees half
 * a file. A failure is not fatal: the shader is simply compiled again next run. */
void console_cache_store(const std::string& path, const void* data, size_t size);

/* `compiled` counts DXC invocations, `from_cache` counts disk hits. */
uint64_t console_shaders_compiled();
uint64_t console_shaders_from_cache();

/* Pipeline-level cache hits: a pair answered by one `.pair.dxil` read. Counted
 * separately so the linked cache's effect is measurable, and reported by the
 * `console_pair_cache_hit` log record. */
uint64_t console_shaders_linked_hits();

/*
 * Prepare one graphics pipeline for the host: when `BX_CONSOLE_SHADERS=1` and both stages are
 * console shaders, translate and compile the pair and point `desc->VS`/`desc->PS` at the DXIL,
 * whose storage the caller keeps in `vs_storage`/`ps_storage` for the PSO call. Leaves `desc`
 * untouched on every other path, so a title that does not opt in, or a pair the translator
 * refuses, behaves exactly as it did before this module existed.
 *
 * `carried` receives the wave lanes the **origin** console container declared in its `PSV0`
 * chunk, read **before** the stage is replaced; the compiled DXIL carries no `PSV0` of its own.
 * It is `known == false` when the container had none, which is an *unknown* wave size -- see
 * `wave_lanes.h` for why that passes rather than refuses. The caller hands it to
 * `BxShaderGate::carry_wave_lanes`.
 *
 * Returns whether the pair was replaced.
 */
bool console_prepare_pair(D3D12_GRAPHICS_PIPELINE_STATE_DESC& desc, std::vector<uint8_t>& vs_storage,
                           std::vector<uint8_t>& ps_storage, BxCarriedWaveLanes& carried);

/*
 * The wave lanes a stage's `PSV0` chunk declares, if it has one. Bounds-checked, so it is safe
 * on a container nobody has validated.
 */
BxCarriedWaveLanes console_wave_lanes(const D3D12_SHADER_BYTECODE& stage);

/*
 * Whether `bytes` is a console container: a `DXBC` container with an `ACCC` chunk and no
 * `DXIL` chunk. Bounds-checked, so it is safe on a container nobody has validated, and it does
 * not need the bridge -- the same scan the gate falls back to when the bridge is missing.
 */
bool console_is_console_shader(const void* bytes, size_t len);

/* Log one `console_shaders` line per distinct outcome. The first occurrence of each outcome is
 * logged; a repeat of an outcome already logged is **not** logged again, so a title that draws a
 * thousand pipelines does not write a thousand identical lines. */
void console_log_once(const char* outcome, bx_log_level_t level, const char* detail);

/* The two counters, for the summary line. */
uint64_t console_shaders_translated();
