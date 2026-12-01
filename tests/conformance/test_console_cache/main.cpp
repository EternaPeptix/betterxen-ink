/*
 * M3-D2: the console-shader disk cache, without a device.
 *
 * `console_cache_path` is a pure function of the source bytes, and
 * `console_cache_store`/`console_cache_read` are the write-through. Feeding the
 * same source twice must make the second read a hit, which is the whole point
 * of the cache: a title that draws the same pipeline every run pays the DXC
 * cost only once.
 *
 * This test does not need dxcompiler.dll, a GPU, or a title: it exercises the
 * cache functions directly. It runs as a PE32+ guest under Wine/CrossOver.
 */

#include <windows.h>

#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#include "console_shaders.h"

static int failures = 0;

#define CHECK(cond, msg)                       \
    do {                                       \
        if (!(cond)) {                         \
            std::printf("FAIL: %s\n", (msg));  \
            ++failures;                        \
        }                                      \
    } while (0)

int main() {
    // Use a unique cache directory per run so a previous run's entries cannot
    // turn the "first read must miss" assertion into a hit. Wine reuses low
    // PIDs, so a timestamp is more reliable than GetCurrentProcessId().
    char cache_dir[MAX_PATH];
    std::snprintf(cache_dir, sizeof(cache_dir), "console-cache-test-%llu",
                  static_cast<unsigned long long>(GetTickCount64()));
    SetEnvironmentVariableA("BX_SHADER_CACHE", cache_dir);
    CreateDirectoryA(cache_dir, nullptr);

    const char* source = "float4 main() : SV_Target0 { return float4(1,0,0,1); }";
    const size_t size = std::strlen(source);

    const std::string path = console_cache_path(source, size, /*pixel=*/true);
    CHECK(!path.empty(), "the cache path must be non-empty");
    CHECK(path.find(".ps.dxil") != std::string::npos, "the pixel-stage suffix must be used");

    std::fprintf(stderr, "console_cache: path=%s\n", path.c_str());
    std::vector<uint8_t> out;
    CHECK(!console_cache_read(path, out), "the first read must miss");

    console_cache_store(path, source, size);
    CHECK(console_cache_read(path, out), "the second read must hit");
    CHECK(out.size() == size, "the cached bytes must match the source");
    CHECK(std::memcmp(out.data(), source, size) == 0, "the cached content must be identical");

    /* A different source must not collide with the first. */
    const char* other = "float4 main() : SV_Target0 { return float4(0,1,0,1); }";
    const std::string other_path = console_cache_path(other, std::strlen(other), true);
    CHECK(other_path != path, "a different source must get a different cache path");

    /* The stage suffix must differ for the same source. */
    const std::string vs_path = console_cache_path(source, size, /*pixel=*/false);
    CHECK(vs_path != path, "the vertex-stage suffix must differ");

    /* ---- Pipeline-level (linked) cache: one entry for a translated VS/PS pair ---- */
    const char* vs_hlsl = "float4 main(uint id : SV_VertexID) : SV_Position { return 0; }";
    const char* ps_hlsl = "float4 main() : SV_Target0 { return float4(1,0,0,1); }";
    const char* layout = "USE CB 0\nUSE TEX 1\n";
    const size_t vs_len = std::strlen(vs_hlsl), ps_len = std::strlen(ps_hlsl);
    const size_t layout_len = std::strlen(layout);

    const std::string linked = console_linked_cache_path(vs_hlsl, vs_len, ps_hlsl, ps_len,
                                                         layout, layout_len);
    CHECK(!linked.empty(), "the linked cache path must be non-empty");
    CHECK(linked.find(".pair.dxil") != std::string::npos, "the linked entry must use the pair suffix");
    CHECK(linked != path && linked != vs_path, "the linked entry must not collide with a stage entry");

    /* A pair that changed in either stage, or whose layout changed, is a different entry:
     * a stale pair must never be served. */
    const std::string ps_changed = console_linked_cache_path(
        vs_hlsl, vs_len, "float4 main() : SV_Target0 { return float4(0,1,0,1); }", 49, layout,
        layout_len);
    const std::string layout_changed =
        console_linked_cache_path(vs_hlsl, vs_len, ps_hlsl, ps_len, "USE CB 0\n", 9);
    CHECK(ps_changed != linked, "a changed pixel stage must get a different linked entry");
    CHECK(layout_changed != linked, "a changed layout must get a different linked entry");

    /* Write-through, then hit: both stages come back byte-exact. */
    std::vector<uint8_t> vs_out, ps_out;
    CHECK(!console_linked_cache_read(linked, vs_out, ps_out), "the first linked read must miss");
    static const uint8_t vs_blob[] = {0x44, 0x58, 0x42, 0x43, 1, 2, 3};
    static const uint8_t ps_blob[] = {0x44, 0x58, 0x42, 0x43, 9, 8, 7, 6, 5};
    console_linked_cache_store(linked, vs_blob, sizeof(vs_blob), ps_blob, sizeof(ps_blob));
    CHECK(console_linked_cache_read(linked, vs_out, ps_out), "the second linked read must hit");
    CHECK(vs_out.size() == sizeof(vs_blob) && std::memcmp(vs_out.data(), vs_blob, sizeof(vs_blob)) == 0,
          "the linked vertex blob must round-trip byte-exact");
    CHECK(ps_out.size() == sizeof(ps_blob) && std::memcmp(ps_out.data(), ps_blob, sizeof(ps_blob)) == 0,
          "the linked pixel blob must round-trip byte-exact");
    /* The counter is separate from the per-stage one, so a linked hit is measurable. */
    CHECK(console_shaders_linked_hits() >= 1, "a linked hit must be counted");
    CHECK(console_shaders_from_cache() >= 2, "a linked hit counts as two stage hits");

    /* A truncated entry is a miss, not a partial DXIL: a corrupt file must not be served. */
    {
        const std::string truncated = console_linked_cache_path(
            vs_hlsl, vs_len, "float4 main() : SV_Target0 { return float4(0,0,1,1); }", 49, layout,
            layout_len);
        HANDLE file = CreateFileA(truncated.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS,
                                  FILE_ATTRIBUTE_NORMAL, nullptr);
        CHECK(file != INVALID_HANDLE_VALUE, "the truncated-entry probe must create its file");
        if (file != INVALID_HANDLE_VALUE) {
            DWORD wrote = 0;
            static const unsigned char partial[] = {'B', 'X', 'L', '1', 0, 0, 0, 0};
            WriteFile(file, partial, sizeof(partial), &wrote, nullptr);
            CloseHandle(file);
        }
        std::vector<uint8_t> tv, tp;
        CHECK(!console_linked_cache_read(truncated, tv, tp),
              "a truncated linked entry must be a miss");
        CHECK(tv.empty() && tp.empty(), "a truncated linked entry must leave both outputs empty");
        DeleteFileA(truncated.c_str());
    }

    /* Leave no trace: the per-run directory is created relative to the CWD, so
     * an unremoved one accumulates in the repository root on every run. */
    DeleteFileA(path.c_str());
    DeleteFileA(linked.c_str());
    RemoveDirectoryA(cache_dir);

    std::printf("console_cache: %d failure(s)\n", failures);
    return failures == 0 ? 0 : 1;
}
