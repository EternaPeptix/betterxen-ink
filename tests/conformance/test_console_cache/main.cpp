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

    /* Leave no trace: the per-run directory is created relative to the CWD, so
     * an unremoved one accumulates in the repository root on every run. */
    DeleteFileA(path.c_str());
    RemoveDirectoryA(cache_dir);

    std::printf("console_cache: %d failure(s)\n", failures);
    return failures == 0 ? 0 : 1;
}
