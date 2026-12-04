/*
 * XMEM_SET_ALLOCATION_HOOKS (authorized GDK documentation, xmem.h): a title exports
 * `__XMemAllocationHooks__ = { AllocRoutine, FreeRoutine }` and XMemAlloc / XMemFree call them.
 * This program is such a title: its hook serves one object type from its own buffer and passes
 * everything else to XMemAllocDefault / XMemFreeDefault.
 */
#include <windows.h>

#include <cstdint>
#include <cstdio>

extern "C" {
__declspec(dllimport) PVOID WINAPI XMemAlloc(SIZE_T size, ULONGLONG attributes);
__declspec(dllimport) VOID WINAPI XMemFree(PVOID address, ULONGLONG attributes);
__declspec(dllimport) PVOID WINAPI XMemAllocDefault(SIZE_T size, ULONGLONG attributes);
__declspec(dllimport) VOID WINAPI XMemFreeDefault(PVOID address, ULONGLONG attributes);
}

namespace {

constexpr ULONGLONG kObjectTypeMask = 0x3fff;   // XALLOC_ATTRIBUTES.ObjectType, bits 0-13
constexpr ULONGLONG kServedType = 4;
alignas(64) unsigned char g_reserved[4096];
int g_allocs = 0;
int g_frees = 0;

PVOID WINAPI alloc_hook(SIZE_T size, ULONGLONG attributes) {
    ++g_allocs;
    if ((attributes & kObjectTypeMask) == kServedType && size <= sizeof(g_reserved)) return g_reserved;
    return XMemAllocDefault(size, attributes);
}

VOID WINAPI free_hook(PVOID address, ULONGLONG attributes) {
    ++g_frees;
    if (address != g_reserved) XMemFreeDefault(address, attributes);
}

} // namespace

struct AllocationHooks {
    PVOID (WINAPI* alloc)(SIZE_T, ULONGLONG);
    VOID (WINAPI* free)(PVOID, ULONGLONG);
};
extern "C" __declspec(dllexport) AllocationHooks __XMemAllocationHooks__ = {alloc_hook, free_hook};

int main() {
    int failed = 0;
    auto check = [&](bool ok, const char* what) {
        if (!ok) {
            std::fprintf(stderr, "FAIL: test_xmem_hooks: %s\n", what);
            ++failed;
        }
    };
    const ULONGLONG allocator_d3d = 128ull << 16;   // AllocatorId, bits 16-23
    void* served = XMemAlloc(256, allocator_d3d | kServedType);
    check(served == g_reserved, "XMemAlloc goes through the title's AllocRoutine");
    void* passed = XMemAlloc(256, allocator_d3d | 1);
    check(passed && passed != g_reserved, "the hook passes other object types to XMemAllocDefault");
    check(g_allocs == 2, "both XMemAlloc calls reached the hook");
    XMemFree(served, allocator_d3d | kServedType);
    XMemFree(passed, allocator_d3d | 1);
    check(g_frees == 2, "XMemFree goes through the title's FreeRoutine");
    void* direct = XMemAllocDefault(64, 0);
    check(direct && g_allocs == 2, "XMemAllocDefault does not call the hook");
    XMemFreeDefault(direct, 0);
    if (failed) return 1;
    std::printf("PASS: test_xmem_hooks\n");
    return 0;
}
