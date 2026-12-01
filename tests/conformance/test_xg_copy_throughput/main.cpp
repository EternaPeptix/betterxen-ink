#include <windows.h>
#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

#include "xg_texture.h"

/*
 * test_xg_copy_throughput - what `xg_xs.dll`'s subresource copies cost, and the
 * evidence that they are byte-exact.
 *
 * This fixture was written to measure a row-band parallel copy: `emit_rows`
 * (linear subresources) split its rows across bands, with `BX_XG_COPY_THREADS`
 * overriding the band count. **The measurement said no.** On the only reachable
 * path - a 64 MiB linear round trip - eight bands ran *slower* than one in all
 * four repeated runs (ratios 0.928, 0.942, 0.904, 0.894, i.e. 5.8-10.6 %
 * slower; median 3.68 ms against 3.41 ms, 17,400 against 18,746 MiB/s), because
 * the copy is memory-bandwidth-bound and each call created seven threads. The
 * parallel copy was reverted and the shim stayed serial, so this tree cannot
 * re-run that comparison; those timings are recorded from the pre-revert
 * measurement runs in `docs/testing/receipts/xg-parallel-detile.md`, and this
 * fixture now measures the serial baseline that any future attempt must beat.
 *
 * What the fixture is for now:
 *
 *  * the serial round trip's throughput and its byte-exactness, over a 64 MiB
 *    position-dependent pattern, checked on every timed iteration;
 *  * the SW_64KB_S positive control - the tiled bytes are **not** a byte copy of
 *    the linear image, so the round trip really exercises tiling;
 *  * the one-tile limit: `copy_tiled_sw64kb_s` implements exactly one 64 KiB
 *    tile, so a 4096-texel-wide SW_64KB_S subresource is refused with
 *    E_INVALIDARG. That is asserted as a canary: when multi-tile support lands
 *    this gate fails, and the docs and this fixture must be updated rather than
 *    the limit being forgotten.
 *
 * Every expected value is re-derived here - the pattern, the sizes, the memcmp -
 * and nothing is read back out of the shim. The throughput gate is a sanity
 * floor (100 MiB/s), not a performance target: this host measures ~18 GiB/s, so
 * a regression to something pathological fails loudly while normal
 * machine-to-machine variation does not.
 */

static int g_failures = 0;
static int g_checks = 0;

static void check(bool ok, const char* msg) {
    g_checks += 1;
    if (!ok) {
        std::fprintf(stderr, "FAIL: %s\n", msg);
        g_failures += 1;
    }
}

static void check_hr(const char* name, HRESULT hr, HRESULT want) {
    g_checks += 1;
    if (hr != want) {
        std::fprintf(stderr,
                     "FAIL: %s hr=0x%08lx want=0x%08lx\n",
                     name,
                     static_cast<unsigned long>(static_cast<uint32_t>(hr)),
                     static_cast<unsigned long>(static_cast<uint32_t>(want)));
        g_failures += 1;
    }
}

static void gate(const char* name, bool ok, const char* detail) {
    std::printf("gate %s %s %s\n", name, ok ? "pass" : "FAIL", detail);
    if (!ok) {
        g_failures += 1;
    }
}

static bx_xg_resource_desc desc_2d(
    uint32_t format,
    uint32_t width,
    uint32_t height,
    uint16_t arrays,
    uint16_t mips,
    uint32_t layout
) {
    bx_xg_resource_desc desc{};
    desc.dimension = BX_XG_DIMENSION_TEXTURE2D;
    desc.width = width;
    desc.height = height;
    desc.depth_or_array_size = arrays;
    desc.mip_levels = mips;
    desc.format = format;
    desc.sample_desc.count = 1u;
    desc.sample_desc.quality = 0u;
    desc.layout = layout;
    return desc;
}

static bx_xg_texture_computer* create_ok(const bx_xg_resource_desc* desc, const char* name) {
    void* object = nullptr;
    const HRESULT hr = XGCreateTextureComputer(desc, &object);
    check_hr(name, hr, S_OK);
    check(object != nullptr, name);
    return static_cast<bx_xg_texture_computer*>(object);
}

static void release_computer(bx_xg_texture_computer* computer) {
    if (computer) {
        computer->lpVtbl->Release(computer);
    }
}

/*
 * The position-dependent source pattern. A 64 MiB buffer makes accidental
 * agreement between a reordered copy and this pattern implausible, and the
 * byte at an offset depends on the offset itself, so a band that starts at
 * the wrong row is visible to the memcmp.
 */
static uint8_t pattern_byte(uint64_t i) {
    return static_cast<uint8_t>((i * 31u + (i >> 8) * 17u) ^ 0x5Au);
}

static void fill_pattern(uint8_t* data, uint64_t size) {
    for (uint64_t i = 0; i < size; ++i) {
        data[i] = pattern_byte(i);
    }
}

static uint8_t* alloc_bytes(uint64_t size, uint8_t fill) {
    uint8_t* data = static_cast<uint8_t*>(std::malloc(static_cast<size_t>(size)));
    if (!data) {
        check(false, "malloc");
        return nullptr;
    }
    std::memset(data, fill, static_cast<size_t>(size));
    return data;
}

/* 4096 x 4096 RGBA8. The linear image and the resource are the same payload:
 * 16384 bytes per row, 4096 rows, exactly 64 MiB. */
static constexpr uint32_t kWidth = 4096u;
static constexpr uint32_t kHeight = 4096u;
static constexpr uint32_t kPixelBytes = 4u;
static constexpr uint64_t kRowBytes = uint64_t(kWidth) * kPixelBytes;
static constexpr uint64_t kImageBytes = kRowBytes * kHeight;
static constexpr uint64_t kTileBytes = 64u * 1024u;
static constexpr uint64_t kResourceBytes = kImageBytes + kTileBytes;
/* The timed pair must be large enough that its throughput is meaningful; this is
 * a property of the fixture, asserted here rather than printed as a gate a
 * broken shim could never fail. */
static_assert(kImageBytes >= 32u * 1024u * 1024u, "timed pair must be at least 32 MiB");
static constexpr int kTimedIterations = 9;
static constexpr double kMinMiBPerSecond = 100.0;

struct Measurement {
    bool ran;
    bool exact;
    uint64_t bytes;
    double median_ns;
    double mib_per_s;
    HRESULT first_bad;
};

static double median_of(std::vector<double>& samples) {
    std::sort(samples.begin(), samples.end());
    return samples[samples.size() / 2u];
}

static HRESULT copy_pair(
    bx_xg_texture_computer* computer,
    const uint8_t* image,
    uint8_t* resource,
    uint8_t* roundtrip
) {
    const HRESULT into = computer->lpVtbl->CopyIntoSubresource(
        computer, resource, kResourceBytes, 0, image, kImageBytes, static_cast<uint32_t>(kRowBytes), 0);
    if (into != S_OK) {
        return into;
    }
    return computer->lpVtbl->CopyFromSubresource(
        computer,
        roundtrip,
        kImageBytes,
        static_cast<uint32_t>(kRowBytes),
        0,
        resource,
        kResourceBytes,
        0);
}

/*
 * One warm-up pair (not timed, but still checked byte-exact), then
 * kTimedIterations timed pairs. The destination is refilled with a pattern the
 * copy never produces outside the timed window, so a missing byte shows up as a
 * mismatch rather than a stale match.
 */
static Measurement measure_serial(
    bx_xg_texture_computer* computer,
    const uint8_t* image,
    uint8_t* resource,
    uint8_t* roundtrip,
    LARGE_INTEGER frequency
) {
    Measurement result{};
    result.bytes = kImageBytes;

    std::memset(roundtrip, 0xA5, static_cast<size_t>(kImageBytes));
    const HRESULT warm = copy_pair(computer, image, resource, roundtrip);
    result.ran = warm == S_OK;
    result.first_bad = warm;
    if (warm != S_OK) {
        return result;
    }
    bool exact = std::memcmp(roundtrip, image, static_cast<size_t>(kImageBytes)) == 0;

    std::vector<double> samples;
    for (int i = 0; i < kTimedIterations; ++i) {
        std::memset(roundtrip, 0xA5, static_cast<size_t>(kImageBytes));
        LARGE_INTEGER begin{};
        LARGE_INTEGER end{};
        QueryPerformanceCounter(&begin);
        const HRESULT hr = copy_pair(computer, image, resource, roundtrip);
        QueryPerformanceCounter(&end);
        if (hr != S_OK) {
            result.first_bad = hr;
            result.ran = false;
            return result;
        }
        exact = exact && std::memcmp(roundtrip, image, static_cast<size_t>(kImageBytes)) == 0;
        samples.push_back(
            static_cast<double>(end.QuadPart - begin.QuadPart) * 1.0e9 / static_cast<double>(frequency.QuadPart));
    }
    result.exact = exact;
    result.median_ns = median_of(samples);
    const double mib = static_cast<double>(kImageBytes) / (1024.0 * 1024.0);
    result.mib_per_s = mib / (result.median_ns / 1.0e9);
    return result;
}

/*
 * Positive control. The implemented SW_64KB_S tile is 128x128 RGBA8 texels,
 * and the copy must reorder it: if the tiled bytes were a byte-identical copy
 * of the linear image, the round trip would prove nothing about tiling and the
 * timing above would not describe a detile. This also checks the tiled copy
 * path for byte-exactness at the one tile it implements.
 */
struct TiledResult {
    bool created;
    uint64_t differing_bytes;
    bool exact;
    HRESULT first_bad;
};

static TiledResult check_tiled_tile() {
    TiledResult result{};
    result.first_bad = S_OK;

    bx_xg_resource_desc desc = desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, 128, 128, 1, 1, BX_XG_LAYOUT_SW_64KB_S);
    bx_xg_texture_computer* computer = create_ok(&desc, "create sw64kb_s 128x128 tile");
    result.created = computer != nullptr;
    if (!computer) {
        return result;
    }

    uint8_t* image = alloc_bytes(kTileBytes, 0);
    uint8_t* resource = alloc_bytes(kTileBytes, 0);
    uint8_t* roundtrip = alloc_bytes(kTileBytes, 0xA5);
    if (!image || !resource || !roundtrip) {
        std::free(image);
        std::free(resource);
        std::free(roundtrip);
        release_computer(computer);
        return result;
    }
    fill_pattern(image, kTileBytes);

    const HRESULT into = computer->lpVtbl->CopyIntoSubresource(
        computer,
        resource,
        kTileBytes,
        0,
        image,
        kTileBytes,
        static_cast<uint32_t>(128u * kPixelBytes),
        0);
    check_hr("sw64kb_s tile CopyIntoSubresource", into, S_OK);
    if (into != S_OK) {
        result.first_bad = into;
    }

    for (uint64_t i = 0; i < kTileBytes; ++i) {
        if (resource[i] != image[i]) {
            result.differing_bytes += 1;
        }
    }

    const HRESULT from = computer->lpVtbl->CopyFromSubresource(
        computer,
        roundtrip,
        kTileBytes,
        static_cast<uint32_t>(128u * kPixelBytes),
        0,
        resource,
        kTileBytes,
        0);
    check_hr("sw64kb_s tile CopyFromSubresource", from, S_OK);
    if (from != S_OK) {
        result.first_bad = from;
    }
    result.exact = from == S_OK && std::memcmp(roundtrip, image, static_cast<size_t>(kTileBytes)) == 0;

    std::free(image);
    std::free(resource);
    std::free(roundtrip);
    release_computer(computer);
    return result;
}

/*
 * The 4096x4096 SW_64KB_S computer the contract names. It is created (the
 * shim reports the single 64 KiB tile), but its subresource is 4096 texels
 * wide against the 128-texel tile, so the copy is refused before any byte
 * moves. Recorded as a note so the fixture's choice of a linear timed pair is
 * evidence, not an assumption. If this ever starts returning S_OK, the
 * block-band path has gained multi-tile support and the timed section above
 * should move to it.
 */
static HRESULT probe_large_tiled(
    const uint8_t* image,
    uint8_t* resource
) {
    bx_xg_resource_desc desc = desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, kWidth, kHeight, 1, 1, BX_XG_LAYOUT_SW_64KB_S);
    void* object = nullptr;
    const HRESULT created = XGCreateTextureComputer(&desc, &object);
    auto* computer = static_cast<bx_xg_texture_computer*>(object);
    uint64_t size = 0;
    if (computer) {
        computer->lpVtbl->GetResourceSizeBytes(computer, &size);
    }
    const HRESULT copy = computer
        ? computer->lpVtbl->CopyIntoSubresource(
              computer, resource, kResourceBytes, 0, image, kImageBytes, static_cast<uint32_t>(kRowBytes), 0)
        : E_POINTER;
    std::printf(
        "note: sw64kb_s_4096 create_hr=0x%08lx size_bytes=%llu copy_hr=0x%08lx "
        "reason=%s\n",
        static_cast<unsigned long>(static_cast<uint32_t>(created)),
        static_cast<unsigned long long>(size),
        static_cast<unsigned long>(static_cast<uint32_t>(copy)),
        (created == S_OK && copy == E_INVALIDARG) ? "single_64kib_tile_cannot_cover_4096x4096" : "unexpected");
    if (computer) {
        release_computer(computer);
    }
    return copy;
}

int main() {
    uint8_t* image = alloc_bytes(kImageBytes, 0);
    uint8_t* resource = alloc_bytes(kResourceBytes, 0);
    uint8_t* roundtrip = alloc_bytes(kImageBytes, 0xA5);
    if (!image || !resource || !roundtrip) {
        std::free(image);
        std::free(resource);
        std::free(roundtrip);
        std::fprintf(stderr, "FAIL: test_xg_copy_throughput allocation\n");
        return 1;
    }
    fill_pattern(image, kImageBytes);

    const HRESULT wide_tiled = probe_large_tiled(image, resource);

    bx_xg_resource_desc linear_desc = desc_2d(DXGI_FORMAT_R8G8B8A8_UNORM, kWidth, kHeight, 1, 1, BX_XG_LAYOUT_LINEAR);
    bx_xg_texture_computer* linear = create_ok(&linear_desc, "create linear 4096x4096");
    if (!linear) {
        std::free(image);
        std::free(resource);
        std::free(roundtrip);
        std::fprintf(stderr, "FAIL: test_xg_copy_throughput (no linear computer)\n");
        return 1;
    }

    LARGE_INTEGER frequency{};
    QueryPerformanceFrequency(&frequency);
    const Measurement measured = measure_serial(linear, image, resource, roundtrip, frequency);
    std::printf(
        "note: linear_pair bytes=%llu median_ns=%.0f mib_per_s=%.1f iterations=%d exact=%s\n",
        static_cast<unsigned long long>(measured.bytes),
        measured.median_ns,
        measured.mib_per_s,
        kTimedIterations,
        measured.exact ? "yes" : "no");

    const TiledResult tiled = check_tiled_tile();

    {
        char detail[256];
        std::snprintf(detail,
                      sizeof detail,
                      "bytes=%llu iterations=%d layout=linear",
                      static_cast<unsigned long long>(kImageBytes),
                      kTimedIterations);
        gate("copy.roundtrip.exact", measured.ran && measured.exact && measured.first_bad == S_OK, detail);
        if (!measured.ran || measured.first_bad != S_OK) {
            std::printf("note: first_bad_hr=0x%08lx\n",
                        static_cast<unsigned long>(static_cast<uint32_t>(measured.first_bad)));
        }
    }

    {
        char detail[256];
        std::snprintf(detail,
                      sizeof detail,
                      "mib_per_s=%.1f floor=%.1f",
                      measured.mib_per_s,
                      kMinMiBPerSecond);
        gate("copy.throughput.sane", measured.ran && measured.mib_per_s >= kMinMiBPerSecond, detail);
    }

    {
        char detail[256];
        std::snprintf(detail,
                      sizeof detail,
                      "tiled_bytes=%llu differing_bytes=%llu layout=sw_64kb_s",
                      static_cast<unsigned long long>(kTileBytes),
                      static_cast<unsigned long long>(tiled.differing_bytes));
        gate("copy.tiling.reorders",
             tiled.created && tiled.first_bad == S_OK && tiled.differing_bytes > 0u,
             detail);
    }

    {
        char detail[256];
        std::snprintf(detail,
                      sizeof detail,
                      "tiled_bytes=%llu bytes=%llu layout=sw_64kb_s",
                      static_cast<unsigned long long>(kTileBytes),
                      static_cast<unsigned long long>(kTileBytes));
        gate("copy.tiled.roundtrip.exact", tiled.created && tiled.exact, detail);
    }

    {
        char detail[256];
        std::snprintf(detail,
                      sizeof detail,
                      "width=%u hr=0x%08lx want=0x%08lx single_tile_bytes=%llu",
                      kWidth,
                      static_cast<unsigned long>(static_cast<uint32_t>(wide_tiled)),
                      static_cast<unsigned long>(static_cast<uint32_t>(E_INVALIDARG)),
                      static_cast<unsigned long long>(kTileBytes));
        gate("copy.tiled.width_limit", wide_tiled == E_INVALIDARG, detail);
    }

    std::free(image);
    std::free(resource);
    std::free(roundtrip);
    release_computer(linear);

    if (g_failures != 0) {
        std::printf("FAIL test_xg_copy_throughput checks=%d median_ns=%.0f mib_per_s=%.1f\n",
                    g_checks,
                    measured.median_ns,
                    measured.mib_per_s);
        std::fprintf(stderr, "FAIL: test_xg_copy_throughput (%d failures / %d checks)\n", g_failures, g_checks);
        return 1;
    }

    std::printf("PASS test_xg_copy_throughput checks=%d median_ns=%.0f mib_per_s=%.1f\n",
                g_checks,
                measured.median_ns,
                measured.mib_per_s);
    return 0;
}
