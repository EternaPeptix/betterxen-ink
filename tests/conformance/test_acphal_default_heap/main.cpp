// AcpHal's default APU heap, in a fresh process: a title that allocates shape contexts before
// any ApuCreateHeap gets a 64 MB default heap (BetterXen's stand-in for the console's default
// non-cached APU heap). test_audio_input creates its own heap first, so this branch needs a
// process of its own.
//
// Expected values come from this file: 64 MiB is the documented-in-CHANGELOG default, so shape
// contexts of exactly 64 MiB must fit and 64 MiB + 64 bytes must not.
#include <windows.h>

#include <cstdint>
#include <cstdio>
#include <string>

extern "C" {
HRESULT WINAPI AcpHalAllocateShapeContexts(void*);
HRESULT WINAPI AcpHalReleaseShapeContexts(void);
HRESULT WINAPI ApuCreateHeap(uint32_t, uint32_t);
void* WINAPI ApuMapApuAddress(uint32_t);
}

namespace {

int g_failures = 0;
void check(bool ok, const char* what) {
    if (!ok) {
        ++g_failures;
        std::printf("FAIL: test_acphal_default_heap: %s\n", what);
    }
}

struct ShapeContexts {
    uint32_t counts[6];   // SRC, EQ/Comp, Filt/Vol, DMA, XMA, PCM
    void* arrays[6];
    uint32_t apu[6];
};
static_assert(sizeof(ShapeContexts) == 96, "SHAPE_CONTEXTS");

constexpr uint32_t kXmaBytes = 64;
constexpr uint32_t kDefaultHeap = 64u << 20;

std::string read_log() {
    char path[MAX_PATH];
    std::string text;
    const DWORD n = GetEnvironmentVariableA("BX_LOG_FILE", path, sizeof(path));
    if (n == 0 || n >= sizeof(path)) return text;
    HANDLE f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr, OPEN_EXISTING, 0, nullptr);
    if (f == INVALID_HANDLE_VALUE) return text;
    char buf[65536];
    DWORD got = 0;
    while (ReadFile(f, buf, sizeof(buf), &got, nullptr) && got) text.append(buf, got);
    CloseHandle(f);
    return text;
}

size_t count_of(const std::string& text, const char* needle) {
    size_t n = 0;
    for (size_t at = text.find(needle); at != std::string::npos; at = text.find(needle, at + 1)) ++n;
    return n;
}

}  // namespace

int main() {
    char probe[8];
    if (GetEnvironmentVariableA("BX_LOG_FILE", probe, sizeof(probe)) == 0) {
        std::printf("FAIL: test_acphal_default_heap: BX_LOG_FILE must be set (run under bx-cli run --log)\n");
        return 1;
    }
    // No ApuCreateHeap. One XMA element more than 64 MiB holds does not fit the default heap...
    ShapeContexts too_big{};
    too_big.counts[4] = kDefaultHeap / kXmaBytes + 1;
    check(AcpHalAllocateShapeContexts(&too_big) == E_OUTOFMEMORY, "64 MiB + 64 bytes exceeds the default heap");
    // ...and exactly 64 MiB does (the failed attempt above left nothing allocated).
    ShapeContexts exact{};
    exact.counts[4] = kDefaultHeap / kXmaBytes;
    check(AcpHalAllocateShapeContexts(&exact) == S_OK && exact.arrays[4] && exact.apu[4],
          "exactly 64 MiB of shape contexts fits the default heap");
    check(exact.apu[4] && ApuMapApuAddress(exact.apu[4]) == exact.arrays[4], "the shape array is an APU heap allocation");
    // The default heap is the heap: a later ApuCreateHeap finds one already created.
    check(ApuCreateHeap(64, 64) == HRESULT_FROM_WIN32(ERROR_BUSY), "ApuCreateHeap after the default heap reports busy");
    check(AcpHalReleaseShapeContexts() == S_OK, "release");
    const std::string log = read_log();
    check(count_of(log, "\"event\":\"apu_default_heap\"") == 1, "the default heap is created once and logged");
    if (g_failures) {
        std::printf("FAIL: test_acphal_default_heap (%d failed)\n", g_failures);
        return 1;
    }
    std::printf("PASS: test_acphal_default_heap\n");
    return 0;
}
