/*
 * xmem exports in the forms the authorized GDK header (xmem.h) declares (#768, #642):
 *   - XMemAllocDefault(Size, Attributes) honours XALLOC_ATTRIBUTES: Alignment (bits 24-28,
 *     1 << code for XALLOC_ALIGNMENT_4 = 2 ... XALLOC_ALIGNMENT_512K = 0x13), PageSize (bits
 *     14-15, 64 KB = 1, 2 MB = 2) and Address32BitMapping (bit 33).
 *   - XMemAllocatePhysicalPages / XMemFreePhysicalPages: page numbers of freed blocks are reused,
 *     and PageArray is _In_reads_ for the free.
 *   - XMemVirtualAlloc(MEM_2MB_PAGES) bases are 2 MB aligned.
 *   - BOOL XMemVirtualQuery(HANDLE Process, PVOID Address, PXMEM_BASIC_INFORMATION Buffer).
 *   - BOOL XMemTransferMemory(XMEM_TRANSFER_TYPE TransferType, SIZE_T TransferSize).
 * Expected values are taken from the header, not from the shim.
 */
#include <windows.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <initializer_list>

#include "bx_xmem_internal.h"

extern "C" {
PVOID WINAPI XMemAllocDefault(SIZE_T, ULONGLONG);
VOID WINAPI XMemFreeDefault(PVOID, ULONGLONG);
PVOID WINAPI XMemVirtualAlloc(PVOID, SIZE_T, DWORD, ULONGLONG, DWORD);
BOOL WINAPI XMemAllocatePhysicalPages(ULONGLONG, PULONG_PTR, PULONG_PTR);
BOOL WINAPI XMemFreePhysicalPages(ULONG_PTR, PULONG_PTR);
BOOL WINAPI XMemVirtualQuery(HANDLE, PVOID, PVOID);
BOOL WINAPI XMemTransferMemory(DWORD, SIZE_T);
}

#define CHECK(condition)                                                                    \
    do {                                                                                    \
        if (!(condition)) {                                                                 \
            std::fprintf(stderr, "test_xmem_gdk_forms:%d: %s (Win32 error %lu)\n", __LINE__, \
                         #condition, static_cast<unsigned long>(GetLastError()));            \
            return 1;                                                                       \
        }                                                                                   \
    } while (false)

namespace {
// MAKE_XALLOC_ATTRIBUTES field positions from xmem.h.
ULONGLONG attributes(ULONGLONG page_size, ULONGLONG alignment, ULONGLONG address_32bit) {
    return (page_size << 14) | (alignment << 24) | (address_32bit << 33);
}

// XMEM_BASIC_INFORMATION, x64 offsets from the header's declaration order.
constexpr size_t kInfoSize = 0x40;
constexpr size_t kBaseAddress = 0x00;
constexpr size_t kAllocationBase = 0x08;
constexpr size_t kRegionSize = 0x18;
constexpr size_t kState = 0x20;
constexpr size_t kProtect = 0x24;
constexpr size_t kXMemFlags = 0x30;
constexpr size_t kTagCode = 0x38;
constexpr size_t kTagFourCC = 0x3C;

template<class T>
T field(const unsigned char* info, size_t offset) {
    T value;
    std::memcpy(&value, info + offset, sizeof(value));
    return value;
}

constexpr ULONGLONG kXMemCpu = 0x1;                 // XMEM_CPU
constexpr DWORD kMem2MbPages = 0x20000000;          // MEM_2MB_PAGES
constexpr ULONGLONG kMem64KPages = 0x20400000;      // MEM_64K_PAGES, the physical page flags
constexpr SIZE_T kTwoMb = 2 * 1024 * 1024;
} // namespace

int main() {
    // --- XMemAllocDefault alignment codes.
    for (ULONGLONG code = 2; code <= 0x13; ++code) {
        const uintptr_t alignment = uintptr_t{1} << code;
        for (SIZE_T size : {SIZE_T{24}, SIZE_T{5000}}) {
            auto* block = static_cast<unsigned char*>(XMemAllocDefault(size, attributes(0, code, 0)));
            CHECK(block && reinterpret_cast<uintptr_t>(block) % alignment == 0);
            std::memset(block, 0x5A, size);
            XMemFreeDefault(block, attributes(0, code, 0));
        }
    }
    // The request seen from a middleware DLL: 64 KB pages, XALLOC_ALIGNMENT_256.
    auto* small = static_cast<unsigned char*>(XMemAllocDefault(200, 0xa8004000ull));
    CHECK(small && reinterpret_cast<uintptr_t>(small) % 256 == 0);
    XMemFreeDefault(small, 0xa8004000ull);
    // A block of at least one large page starts on that page's boundary.
    auto* page64 = static_cast<unsigned char*>(XMemAllocDefault(64 * 1024, attributes(1, 0, 0)));
    CHECK(page64 && reinterpret_cast<uintptr_t>(page64) % (64 * 1024) == 0);
    auto* page2m = static_cast<unsigned char*>(XMemAllocDefault(kTwoMb, attributes(2, 0, 0)));
    CHECK(page2m && reinterpret_cast<uintptr_t>(page2m) % kTwoMb == 0);
    page2m[kTwoMb - 1] = 1;
    // Address32BitMapping keeps the whole block below 4 GB.
    auto* low = static_cast<unsigned char*>(XMemAllocDefault(100000, attributes(0, 0x8, 1)));
    CHECK(low && reinterpret_cast<uintptr_t>(low) % 256 == 0);
    CHECK(reinterpret_cast<uintptr_t>(low) + 100000 <= 0x100000000ull);
    low[99999] = 2;
    bx_xmem_stats_t stats{};
    bx_xmem_get_internal_stats(&stats);
    CHECK(stats.committed_virtual_bytes == 64 * 1024 + kTwoMb + 100000);
    XMemFreeDefault(page64, 0);
    XMemFreeDefault(page2m, 0);
    XMemFreeDefault(low, 0);
    bx_xmem_get_internal_stats(&stats);
    CHECK(stats.committed_virtual_bytes == 0);

    // --- Physical page numbers are reused: more than 8,192 allocate/free pairs succeed, and every
    // number keeps the rules (4 KiB frames, multiples of 16, allocations on 16 MB boundaries, 0
    // unused, below 2^25).
    ULONG_PTR first_number = 0;
    for (int i = 0; i < 9000; ++i) {
        ULONG_PTR count = 2;
        ULONG_PTR pages[2]{};
        CHECK(XMemAllocatePhysicalPages(kMem64KPages, &count, pages));
        CHECK(count == 2 && pages[0] != 0 && pages[0] % 0x1000 == 0 && pages[1] == pages[0] + 16);
        CHECK(pages[1] < (ULONG_PTR{1} << 25));
        if (i == 0) first_number = pages[0];
        CHECK(pages[0] == first_number);
        const ULONG_PTR kept[2] = {pages[0], pages[1]};
        CHECK(XMemFreePhysicalPages(2, pages));
        // _In_reads_: the caller's array is not written.
        CHECK(pages[0] == kept[0] && pages[1] == kept[1]);
    }
    // A live block keeps its numbers; the next allocation takes the next free 16 MB boundary.
    ULONG_PTR count = 1;
    ULONG_PTR held[1]{};
    CHECK(XMemAllocatePhysicalPages(kMem64KPages, &count, held));
    ULONG_PTR other[1]{};
    count = 1;
    CHECK(XMemAllocatePhysicalPages(kMem64KPages, &count, other));
    CHECK(other[0] != held[0] && other[0] % 0x1000 == 0);
    CHECK(XMemFreePhysicalPages(1, held));
    ULONG_PTR again[1]{};
    count = 1;
    CHECK(XMemAllocatePhysicalPages(kMem64KPages, &count, again));
    CHECK(again[0] == held[0]);
    CHECK(XMemFreePhysicalPages(1, again));
    CHECK(XMemFreePhysicalPages(1, other));

    // --- MEM_2MB_PAGES allocations start on a 2 MB boundary.
    auto* two_mb = static_cast<unsigned char*>(
        XMemVirtualAlloc(nullptr, 2 * kTwoMb, MEM_RESERVE | MEM_COMMIT | kMem2MbPages, kXMemCpu, PAGE_READWRITE));
    CHECK(two_mb && reinterpret_cast<uintptr_t>(two_mb) % kTwoMb == 0);
    two_mb[0] = 7;

    // --- XMemVirtualQuery(Process, Address, Buffer).
    unsigned char info[kInfoSize + 8];
    std::memset(info, 0xCC, sizeof(info));
    CHECK(XMemVirtualQuery(GetCurrentProcess(), two_mb + 4096, info));
    CHECK(field<PVOID>(info, kAllocationBase) == two_mb);
    // BaseAddress is the page holding Address; the region runs from there.
    CHECK(field<PVOID>(info, kBaseAddress) == two_mb + 4096);
    CHECK(field<SIZE_T>(info, kRegionSize) == 2 * kTwoMb - 4096);
    CHECK(field<DWORD>(info, kState) == MEM_COMMIT && field<DWORD>(info, kProtect) == PAGE_READWRITE);
    CHECK(field<ULONGLONG>(info, kXMemFlags) == kXMemCpu);
    CHECK(field<DWORD>(info, kTagCode) == 0 && field<DWORD>(info, kTagFourCC) == 0);
    for (size_t i = kInfoSize; i < sizeof(info); ++i) CHECK(info[i] == 0xCC);
    CHECK(VirtualFree(two_mb, 0, MEM_RELEASE));

    // XMemFlags of a reservation are reported for its later commits too.
    constexpr ULONGLONG kFlags = 0x9;   // any XMemFlags value the caller passed
    auto* reserved = static_cast<unsigned char*>(
        XMemVirtualAlloc(nullptr, 3 * 65536, MEM_RESERVE, kFlags, PAGE_READWRITE));
    CHECK(reserved);
    CHECK(XMemVirtualAlloc(reserved + 65536, 65536, MEM_COMMIT, kFlags, PAGE_READWRITE) == reserved + 65536);
    CHECK(XMemVirtualQuery(GetCurrentProcess(), reserved + 65536, info));
    CHECK(field<DWORD>(info, kState) == MEM_COMMIT && field<ULONGLONG>(info, kXMemFlags) == kFlags);
    CHECK(XMemVirtualQuery(GetCurrentProcess(), reserved, info));
    CHECK(field<DWORD>(info, kState) == MEM_RESERVE && field<ULONGLONG>(info, kXMemFlags) == kFlags);
    CHECK(VirtualFree(reserved, 0, MEM_RELEASE));

    // Memory xmem did not reserve reports XMemFlags 0.
    auto* plain = static_cast<unsigned char*>(VirtualAlloc(nullptr, 65536, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE));
    CHECK(plain && XMemVirtualQuery(GetCurrentProcess(), plain, info));
    CHECK(field<ULONGLONG>(info, kXMemFlags) == 0 && field<DWORD>(info, kState) == MEM_COMMIT);
    CHECK(VirtualFree(plain, 0, MEM_RELEASE));

    // A NULL buffer is refused.
    CHECK(!XMemVirtualQuery(GetCurrentProcess(), &info, nullptr));

    // --- XMemTransferMemory(TransferType, TransferSize).
    bx_xmem_get_internal_stats(&stats);
    const uint64_t limit = stats.title_limit_bytes;
    CHECK(XMemTransferMemory(0, 0));    // XMemTransferTitleToSystem, nothing
    CHECK(XMemTransferMemory(2, 0));    // XMemTransferToolsToTitle, nothing
    SetLastError(0);
    CHECK(!XMemTransferMemory(3, 0));   // not an XMEM_TRANSFER_TYPE
    CHECK(GetLastError() == ERROR_INVALID_PARAMETER);
    SetLastError(0);
    CHECK(!XMemTransferMemory(1, 4096));   // tools memory is not available here
    CHECK(GetLastError() == ERROR_NOT_SUPPORTED);
    bx_xmem_get_internal_stats(&stats);
    CHECK(stats.title_limit_bytes == limit);
    // Title to system moves whole 2 MB units out of the title cap.
    CHECK(XMemTransferMemory(0, 1));
    bx_xmem_get_internal_stats(&stats);
    CHECK(stats.title_limit_bytes == limit - kTwoMb);
    SetLastError(0);
    CHECK(!XMemTransferMemory(0, static_cast<SIZE_T>(limit)));
    CHECK(GetLastError() == ERROR_NOT_ENOUGH_MEMORY);

    std::puts("test_xmem_gdk_forms: passed");
    return 0;
}
