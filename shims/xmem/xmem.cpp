#include <windows.h>
#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <map>
#include <mutex>
#include <utility>

#include "bx_log.h"
#include "bx_xmem_internal.h"
#include "xmem_accounting.h"

namespace {
constexpr SIZE_T heap_alignment = 64;

struct VirtualCommit {
    uintptr_t begin;
    uintptr_t end;
    PVOID allocation_base;
};

// The shim build disables exceptions. Grow the table before committing pages
// so a bookkeeping allocation failure leaves the Win32 allocation untouched.
struct CommitTable {
    VirtualCommit* entries = nullptr;
    size_t count = 0;
    size_t capacity = 0;

    CommitTable() = default;
    CommitTable(const CommitTable&) = delete;
    CommitTable& operator=(const CommitTable&) = delete;
    ~CommitTable() { std::free(entries); }

    VirtualCommit* begin() const { return entries; }
    VirtualCommit* end() const { return count ? entries + count : entries; }

    bool append(VirtualCommit commit) {
        if (count == capacity) {
            const size_t max_entries = std::numeric_limits<size_t>::max() / sizeof(commit);
            if (capacity > max_entries / 2) return false;
            const size_t next_capacity = capacity ? capacity * 2 : 8;
            auto* next = static_cast<VirtualCommit*>(
                std::realloc(entries, next_capacity * sizeof(commit)));
            if (!next) return false;
            entries = next;
            capacity = next_capacity;
        }
        entries[count++] = commit;
        return true;
    }

    void swap(CommitTable& other) {
        std::swap(entries, other.entries);
        std::swap(count, other.count);
        std::swap(capacity, other.capacity);
    }
};

std::mutex usage_lock;
CommitTable virtual_commits;
uint64_t heap_bytes = 0;
uint64_t virtual_bytes = 0;
uint64_t physical_bytes = 0;
/* Bytes admitted through bx_xmem_try_charge_external() on behalf of other
 * DLLs (e.g. d3d12_xs private host heaps). Counted in can_commit so both
 * allocation orders (graphics-first or xmem-first) obey one title cap. */
uint64_t external_bytes = 0;
uint64_t peak_bytes = 0;
// Bytes XMemTransferMemory(XMemTransferTitleToSystem) gave to the system: the title cap is lower by
// that much.
uint64_t transferred_to_system = 0;

uint64_t title_limit() {
    const auto* config = bx_get_runtime_config();
    const uint64_t configured = config ? config->title_memory_limit_bytes : (8ULL << 30);
    return configured > transferred_to_system ? configured - transferred_to_system : 0;
}

bool can_commit(uint64_t bytes) {
    const uint64_t limit = title_limit();
    const uint64_t used = heap_bytes + virtual_bytes + physical_bytes + external_bytes;
    return used <= limit && bytes <= limit - used;
}

void update_peak() {
    peak_bytes = std::max(peak_bytes, heap_bytes + virtual_bytes + physical_bytes + external_bytes);
}

uintptr_t region_end(const MEMORY_BASIC_INFORMATION& region) {
    return reinterpret_cast<uintptr_t>(region.BaseAddress) + region.RegionSize;
}

// The export table has no XMemVirtualFree. Reconcile tracked ranges with
// Win32 when the guest releases or decommits pages using VirtualFree.
bool refresh_virtual_commits() {
    CommitTable live;
    uint64_t bytes = 0;
    for (const auto& commit : virtual_commits) {
        uintptr_t cursor = commit.begin;
        while (cursor < commit.end) {
            MEMORY_BASIC_INFORMATION region{};
            if (!VirtualQuery(reinterpret_cast<PVOID>(cursor), &region, sizeof(region))) {
                break;
            }
            const uintptr_t end = std::min(commit.end, region_end(region));
            if (end <= cursor) break;
            if (region.State == MEM_COMMIT && region.AllocationBase == commit.allocation_base) {
                if (!live.append({cursor, end, commit.allocation_base})) return false;
                bytes += end - cursor;
            }
            cursor = end;
        }
    }
    virtual_commits.swap(live);
    virtual_bytes = bytes;
    return true;
}

// XMEM_SET_ALLOCATION_HOOKS (xmem.h, authorized GDK documentation): the title exports
// `__XMemAllocationHooks__ = { AllocRoutine, FreeRoutine }`, and XMemAlloc / XMemFree call those
// routines instead of the default allocator. A hook usually handles the allocations it cares
// about and passes the rest to XMemAllocDefault / XMemFreeDefault.
struct AllocationHooks {
    PVOID (WINAPI* alloc)(SIZE_T size, ULONGLONG attributes);
    VOID (WINAPI* free)(PVOID address, ULONGLONG attributes);
};

const AllocationHooks& title_hooks() {
    static const AllocationHooks hooks = [] {
        AllocationHooks found{};
        const auto* exported = reinterpret_cast<const AllocationHooks*>(
            reinterpret_cast<void*>(GetProcAddress(GetModuleHandleW(nullptr), "__XMemAllocationHooks__")));
        if (exported) found = *exported;
        if (found.alloc || found.free) {
            char detail[96];
            std::snprintf(detail, sizeof(detail), "alloc=%d free=%d", found.alloc ? 1 : 0, found.free ? 1 : 0);
            bx_log_emit(BX_LOG_INFO, "xmem", "allocation_hooks", detail);
        }
        return found;
    }();
    return hooks;
}

SIZE_T page_size() {
    static const SIZE_T size = [] {
        SYSTEM_INFO info{};
        GetSystemInfo(&info);
        return info.dwPageSize;
    }();
    return size;
}

using VirtualAlloc2Fn = PVOID (WINAPI*)(HANDLE, PVOID, SIZE_T, ULONG, ULONG, MEM_EXTENDED_PARAMETER*, ULONG);

// VirtualAlloc for an allocation the system places, with a base alignment (0, or a multiple of
// the 64 KiB allocation granularity) and a highest ending address (0: none).
PVOID virtual_alloc_placed(SIZE_T size, DWORD type, DWORD protect, SIZE_T alignment, uintptr_t highest) {
    if (alignment <= 64 * 1024 && !highest) return VirtualAlloc(nullptr, size, type, protect);
    static const auto virtual_alloc2 = reinterpret_cast<VirtualAlloc2Fn>(
        reinterpret_cast<void*>(GetProcAddress(GetModuleHandleW(L"kernelbase.dll"), "VirtualAlloc2")));
    if (!virtual_alloc2) {
        SetLastError(ERROR_NOT_SUPPORTED);
        return nullptr;
    }
    MEM_ADDRESS_REQUIREMENTS requirements{};
    requirements.Alignment = alignment > 64 * 1024 ? alignment : 0;
    requirements.HighestEndingAddress = highest ? reinterpret_cast<PVOID>(highest) : nullptr;
    MEM_EXTENDED_PARAMETER parameter{};
    parameter.Type = MemExtendedParameterAddressRequirements;
    parameter.Pointer = &requirements;
    return virtual_alloc2(GetCurrentProcess(), nullptr, size, type, protect, &parameter, 1);
}

// XALLOC_ATTRIBUTES (xmem.h, authorized GDK header): ObjectType:14, PageSize:2, AllocatorId:8,
// Alignment:5, MemoryType:4, Address32BitMapping:1. XALLOC_ALIGNMENT_4 (2) to _512K (0x13) are
// 1 << code bytes and XALLOC_ALIGNMENT_ANY is 0. A block at least as large as its
// XALLOC_PAGESIZE_64KB (1) or _2MB (2) page also starts on a page boundary; a smaller block shares
// a page with others and gets only its alignment code, so small middleware blocks do not each take
// a 64 KiB allocation. XALLOC_PAGESIZE_4KB (0) is not taken as an alignment: nearly every request
// carries it.
struct AllocRequest {
    SIZE_T alignment;
    bool below_4gb;
};

AllocRequest decode_attributes(uint64_t attributes, SIZE_T size) {
    const unsigned page_size_code = static_cast<unsigned>((attributes >> 14) & 0x3);
    const unsigned alignment_code = static_cast<unsigned>((attributes >> 24) & 0x1F);
    SIZE_T alignment = heap_alignment;
    if (alignment_code >= 2 && alignment_code <= 0x13) {
        alignment = std::max<SIZE_T>(alignment, SIZE_T{1} << alignment_code);
    }
    const SIZE_T large_page = page_size_code == 1 ? 64 * 1024 : page_size_code == 2 ? 2 * 1024 * 1024 : 0;
    if (large_page && size >= large_page) alignment = std::max(alignment, large_page);
    return {alignment, ((attributes >> 33) & 1) != 0};
}

// XMemAllocDefault blocks aligned up to 4 KiB come from the C heap, with a HeapHeader just before
// the returned address. Larger alignments, and blocks that must end below 4 GB, are their own
// VirtualAlloc allocations, recorded here by address; XMemFreeDefault looks here first.
struct HeapHeader {
    void* raw;
    SIZE_T size;
};
constexpr SIZE_T max_heap_alignment = 4096;
std::map<uintptr_t, SIZE_T> virtual_blocks;   // guarded by usage_lock

// The bytes of the allocation that starts at `base`: its regions sharing that AllocationBase, or 0
// when no allocation starts there.
uintptr_t allocation_extent(uintptr_t base) {
    uintptr_t cursor = base;
    for (;;) {
        MEMORY_BASIC_INFORMATION region{};
        if (!VirtualQuery(reinterpret_cast<PVOID>(cursor), &region, sizeof(region)) || region.State == MEM_FREE
            || reinterpret_cast<uintptr_t>(region.AllocationBase) != base) {
            break;
        }
        cursor = reinterpret_cast<uintptr_t>(region.BaseAddress) + region.RegionSize;
    }
    return cursor - base;
}

// The XMemFlags given to XMemVirtualAlloc, by reservation, for XMemVirtualQuery. The title frees
// with VirtualFree, which xmem does not see, so a record is checked when it is used: a plain
// reservation must still be one allocation of the extent it had, and a placeholder reservation
// (which the title and xmem split into views) must still not be free at its base. A stale record
// is dropped.
struct FlagRange {
    uintptr_t end;
    uint64_t flags;
    uintptr_t extent;   // 0 for placeholder reservations
};
std::map<uintptr_t, FlagRange> flag_ranges;   // guarded by usage_lock

// The caller holds usage_lock.
void record_flags_locked(PVOID base, SIZE_T size, uint64_t flags, bool placeholder) {
    if (!base || !size) return;
    const auto begin = reinterpret_cast<uintptr_t>(base);
    const uintptr_t end = begin + size;
    auto at = flag_ranges.lower_bound(begin);
    if (at != flag_ranges.begin() && std::prev(at)->second.end > begin) --at;
    while (at != flag_ranges.end() && at->first < end) at = flag_ranges.erase(at);
    flag_ranges[begin] = {end, flags, placeholder ? 0 : allocation_extent(begin)};
}

void record_flags(PVOID base, SIZE_T size, uint64_t flags, bool placeholder) {
    std::lock_guard guard(usage_lock);
    record_flags_locked(base, size, flags, placeholder);
}

bool lookup_flags(uintptr_t address, uint64_t* flags) {
    std::lock_guard guard(usage_lock);
    auto at = flag_ranges.upper_bound(address);
    if (at == flag_ranges.begin()) return false;
    --at;
    if (address >= at->second.end) return false;
    MEMORY_BASIC_INFORMATION region{};
    const bool live = at->second.extent
        ? allocation_extent(at->first) == at->second.extent
        : VirtualQuery(reinterpret_cast<PVOID>(at->first), &region, sizeof(region)) && region.State != MEM_FREE;
    if (!live) {
        flag_ranges.erase(at);
        return false;
    }
    *flags = at->second.flags;
    return true;
}

// The title's own process: GetCurrentProcess() or another handle to it.
bool is_current_process(HANDLE process) {
    return process == GetCurrentProcess() || (process && GetProcessId(process) == GetCurrentProcessId());
}
} // namespace

extern "C" {

/*
 * XMemAllocDefault(Size, Attributes) honours the XALLOC_ATTRIBUTES alignment, the 64 KB and 2 MB
 * page sizes (as alignments, for blocks of at least a page) and Address32BitMapping, which keeps
 * the block below 4 GB (#768). The
 * memory type selects console memory the host does not distinguish. Every block is at least
 * 64-byte aligned, as before.
 */
PVOID WINAPI XMemAllocDefault(SIZE_T size, uint64_t attributes) {
    if (size == 0) size = 16;
    const AllocRequest request = decode_attributes(attributes, size);
    const bool virtual_block = request.alignment > max_heap_alignment || request.below_4gb;
    const SIZE_T page = page_size();
    const SIZE_T overhead = virtual_block ? page : request.alignment + sizeof(HeapHeader);
    if (size > std::numeric_limits<SIZE_T>::max() - overhead) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return nullptr;
    }

    std::lock_guard guard(usage_lock);
    if (!can_commit(size) && (!refresh_virtual_commits() || !can_commit(size))) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return nullptr;
    }

    unsigned char* block = nullptr;
    if (virtual_block) {
        const SIZE_T committed = (size + page - 1) / page * page;
        block = static_cast<unsigned char*>(virtual_alloc_placed(
            committed, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE, request.alignment,
            request.below_4gb ? 0xFFFFFFFFull : 0));
        if (block && reinterpret_cast<uintptr_t>(block) % request.alignment != 0) {
            VirtualFree(block, 0, MEM_RELEASE);
            block = nullptr;
            SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        }
        if (!block) {
            char detail[160];
            std::snprintf(detail, sizeof(detail), "size=0x%llx attributes=0x%llx alignment=0x%llx error=%lu",
                          static_cast<unsigned long long>(size), static_cast<unsigned long long>(attributes),
                          static_cast<unsigned long long>(request.alignment),
                          static_cast<unsigned long>(GetLastError()));
            bx_log_emit(BX_LOG_WARN, "xmem", "alloc_default_failed", detail);
            SetLastError(ERROR_NOT_ENOUGH_MEMORY);
            return nullptr;
        }
        virtual_blocks[reinterpret_cast<uintptr_t>(block)] = size;
    } else {
        auto* raw = static_cast<unsigned char*>(std::malloc(size + overhead));
        if (!raw) {
            SetLastError(ERROR_NOT_ENOUGH_MEMORY);
            return nullptr;
        }
        const uintptr_t first = reinterpret_cast<uintptr_t>(raw) + sizeof(HeapHeader);
        block = reinterpret_cast<unsigned char*>((first + request.alignment - 1) & ~(request.alignment - 1));
        const HeapHeader header{raw, size};
        std::memcpy(block - sizeof(header), &header, sizeof(header));
    }
    heap_bytes += size;
    update_peak();
    return block;
}

VOID WINAPI XMemFreeDefault(PVOID address, uint64_t /*attributes*/) {
    if (!address) return;
    std::lock_guard guard(usage_lock);
    const auto found = virtual_blocks.find(reinterpret_cast<uintptr_t>(address));
    if (found != virtual_blocks.end()) {
        heap_bytes -= found->second;
        virtual_blocks.erase(found);
        VirtualFree(address, 0, MEM_RELEASE);
        return;
    }
    HeapHeader header;
    std::memcpy(&header, static_cast<unsigned char*>(address) - sizeof(header), sizeof(header));
    heap_bytes -= header.size;
    std::free(header.raw);
}

PVOID WINAPI XMemAlloc(SIZE_T size, uint64_t attributes) {
    if (const auto alloc = title_hooks().alloc) return alloc(size, attributes);
    return XMemAllocDefault(size, attributes);
}

VOID WINAPI XMemFree(PVOID address, uint64_t attributes) {
    if (const auto free_routine = title_hooks().free) {
        free_routine(address, attributes);
        return;
    }
    XMemFreeDefault(address, attributes);
}

/*
 * XMemVirtualAlloc(BaseAddress, Size, AllocationType, XMemFlags, PageProtection), as the
 * authorized GDK documentation gives it. AllocationType may carry MEM_64K_PAGES (0x20400000) or
 * MEM_2MB_PAGES (0x20000000). An XMEM_MAPPABLE (0x20) reservation is a placeholder for
 * XMemMapPhysicalPages. The other XMemFlags (CPU, graphics, address-width limits) select
 * console memory types the host does not distinguish, so plain reservations and commits
 * ignore them.
 */
PVOID WINAPI XMemVirtualAlloc(PVOID address, SIZE_T size, DWORD alloc_type, uint64_t xmem_flags,
                              DWORD protect) {
    constexpr DWORD mem_64k_pages = 0x20400000;
    constexpr DWORD mem_2mb_pages = 0x20000000;
    constexpr DWORD mem_reserve_placeholder = 0x00040000;
    constexpr DWORD mem_replace_placeholder = 0x00004000;
    constexpr uint64_t xmem_mappable = 0x20;
    constexpr uint64_t xmem_graphics_32bit_address = 0x7;
    // PAGE_GRAPHICS_* bits (0x800 and up) set the GPU view, which the host does not have; the
    // CPU protection is the low byte.
    const DWORD cpu_protect = protect & 0xFF;
    const uintptr_t highest = (xmem_flags & xmem_graphics_32bit_address) == xmem_graphics_32bit_address
        ? 0xFFFFFFFFull : 0;
    if (xmem_flags & xmem_mappable) {
        const SIZE_T mappable_page = (alloc_type & mem_64k_pages) == mem_64k_pages ? 64 * 1024
            : (alloc_type & mem_2mb_pages) ? 2 * 1024 * 1024 : 0;
        if (!mappable_page || !(alloc_type & MEM_RESERVE) || (alloc_type & MEM_COMMIT)) {
            SetLastError(ERROR_INVALID_PARAMETER);
            return nullptr;
        }
        PVOID mappable = bx_xmem::reserve_mappable(address, size, mappable_page, cpu_protect,
                                                   (alloc_type & mem_replace_placeholder) != 0, highest);
                     (unsigned long long)xmem_flags, (unsigned long)protect, mappable);
        record_flags(mappable, size, xmem_flags, true);
        return mappable;
    }
    // A GPU-only reservation of 64 KiB or 2 MiB pages (no CPU access, a PAGE_GRAPHICS_* bit set) is
    // a GPU address window the title fills with CopyPageMappingsX / CopyPageMappingsBatchX. It is
    // reserved as a mappable placeholder so the page-pool pages can be mapped into it; the views
    // are CPU readable and writable, since BetterXen works the GPU side through CPU addresses.
    const bool large_pages = (alloc_type & mem_64k_pages) == mem_64k_pages || (alloc_type & mem_2mb_pages);
    if (large_pages && (alloc_type & MEM_RESERVE) && !(alloc_type & (MEM_COMMIT | mem_replace_placeholder)) &&
        cpu_protect == PAGE_NOACCESS && (protect & ~0xFFu) != 0) {
        const SIZE_T window_page = (alloc_type & mem_64k_pages) == mem_64k_pages ? 64 * 1024 : 2 * 1024 * 1024;
        PVOID window = bx_xmem::reserve_mappable(address, size, window_page, PAGE_READWRITE, false, highest);
                     (unsigned long long)xmem_flags, (unsigned long)protect, window,
                     (unsigned long long)window_page);
        char detail[200];
        std::snprintf(detail, sizeof(detail), "GPU window %p size=0x%llx page=0x%llx flags=0x%llx protect=0x%lx -> %p",
                      address, static_cast<unsigned long long>(size), static_cast<unsigned long long>(window_page),
                      static_cast<unsigned long long>(xmem_flags), static_cast<unsigned long>(protect), window);
        bx_log_emit(window ? BX_LOG_INFO : BX_LOG_WARN, "xmem", "gpu_window", detail);
        record_flags(window, size, xmem_flags, true);
        return window;
    }
    if (alloc_type & mem_reserve_placeholder) {
        if ((alloc_type & (MEM_COMMIT | mem_replace_placeholder)) || !(alloc_type & MEM_RESERVE)) {
            SetLastError(ERROR_INVALID_PARAMETER);
            return nullptr;
        }
        PVOID placeholder = bx_xmem::reserve_placeholder(address, size, highest);
        record_flags(placeholder, size, xmem_flags, true);
        return placeholder;
    }
    if (alloc_type & mem_replace_placeholder) {
        // Committing over a title-managed placeholder is not implemented (no caller seen yet).
        BX_STUB_LOG("xmem.dll", "XMemVirtualAlloc(MEM_REPLACE_PLACEHOLDER)");
        SetLastError(ERROR_NOT_SUPPORTED);
        return nullptr;
    }
    /* Strip console-only high bits before forwarding to standard Win32 VirtualAlloc. */
    DWORD win_alloc = alloc_type & (MEM_COMMIT | MEM_RESERVE | MEM_RESET | MEM_TOP_DOWN);
    if (win_alloc == 0) win_alloc = MEM_COMMIT | MEM_RESERVE;
    const DWORD win_prot = protect & (0xFFu | PAGE_GUARD | PAGE_NOCACHE | PAGE_WRITECOMBINE);
    /* MEM_RESET combined with MEM_COMMIT is rejected by Win32 VirtualAlloc, so returning
     * early here cannot commit pages outside the working-set budget. */
    // A reservation the system places with 2 MB pages starts on a 2 MB boundary, as console bases
    // do, and XMEM_GRAPHICS_32BIT_ADDRESS keeps it below 4 GB (#768).
    const bool two_mb_pages = (alloc_type & mem_2mb_pages) && (alloc_type & mem_64k_pages) != mem_64k_pages;
    const SIZE_T placed_alignment = two_mb_pages ? 2 * 1024 * 1024 : 0;
    if (!(win_alloc & MEM_COMMIT) || (win_alloc & MEM_RESET)) {
        PVOID result = address || !(win_alloc & MEM_RESERVE)
            ? VirtualAlloc(address, size, win_alloc, win_prot)
            : virtual_alloc_placed(size, win_alloc, win_prot, placed_alignment, highest);
        if (result && (win_alloc & MEM_RESERVE)) record_flags(result, size, xmem_flags, false);
        if (size >= (SIZE_T{256} << 20)) {
            char detail[200];
            std::snprintf(detail, sizeof(detail), "reserve %p size=0x%llx type=0x%lx flags=0x%llx protect=0x%lx -> %p",
                          address, static_cast<unsigned long long>(size), static_cast<unsigned long>(alloc_type),
                          static_cast<unsigned long long>(xmem_flags), static_cast<unsigned long>(protect), result);
            bx_log_emit(BX_LOG_INFO, "xmem", "large_reservation", detail);
        }
        return result;
    }

    const uintptr_t requested = reinterpret_cast<uintptr_t>(address);
    const SIZE_T page = page_size();
    // Explicit reservations round down to allocation granularity.
    SIZE_T alignment = page;
    if (win_alloc & MEM_RESERVE) {
        SYSTEM_INFO info{};
        GetSystemInfo(&info);
        alignment = info.dwAllocationGranularity;
    }
    const uintptr_t begin = requested - requested % alignment;
    constexpr uintptr_t max_address = std::numeric_limits<uintptr_t>::max();
    if (!size || requested > max_address - (page - 1)
        || size > max_address - requested - (page - 1)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    const uintptr_t end = (requested + size + page - 1) & ~(page - 1);

    std::lock_guard guard(usage_lock);
    if (!refresh_virtual_commits()) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return nullptr;
    }

    CommitTable next;
    for (const auto& commit : virtual_commits) {
        if (!next.append(commit)) {
            SetLastError(ERROR_NOT_ENOUGH_MEMORY);
            return nullptr;
        }
    }

    uint64_t charge = end - begin;
    uintptr_t cursor = begin;
    if (address && !(win_alloc & MEM_RESERVE)) {
        for (const auto& commit : virtual_commits) {
            if (commit.end <= cursor) continue;
            if (commit.begin >= end) break;
            if (cursor < commit.begin && !next.append({cursor, commit.begin, nullptr})) {
                SetLastError(ERROR_NOT_ENOUGH_MEMORY);
                return nullptr;
            }
            const uintptr_t overlap_end = std::min(end, commit.end);
            charge -= overlap_end - std::max(cursor, commit.begin);
            cursor = overlap_end;
        }
    }
    if ((cursor < end && !next.append({cursor, end, nullptr})) || !can_commit(charge)) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return nullptr;
    }

    PVOID allocation = address ? VirtualAlloc(address, size, win_alloc, win_prot)
        : virtual_alloc_placed(size, win_alloc, win_prot, placed_alignment, highest);
    if (allocation && (win_alloc & MEM_RESERVE)) record_flags_locked(allocation, size, xmem_flags, false);
    if (!allocation || next.count == virtual_commits.count) return allocation;

    MEMORY_BASIC_INFORMATION region{};
    // A successful commit establishes a region containing the returned address.
    VirtualQuery(allocation, &region, sizeof(region));
    const uintptr_t relocation = address ? 0 : reinterpret_cast<uintptr_t>(allocation);
    for (size_t i = virtual_commits.count; i < next.count; ++i) {
        next.entries[i].begin += relocation;
        next.entries[i].end += relocation;
        next.entries[i].allocation_base = region.AllocationBase;
    }
    std::sort(next.begin(), next.end(), [](const auto& lhs, const auto& rhs) {
        return lhs.begin < rhs.begin;
    });
    virtual_commits.swap(next);
    virtual_bytes += charge;
    update_peak();
    return allocation;
}

// XMEM_BASIC_INFORMATION (xmem.h, authorized GDK header): MEMORY_BASIC_INFORMATION's fields, then
// XMemFlags, TagCode and TagFourCC; 0x40 bytes on x64.
struct XMemBasicInformation {
    PVOID base_address;
    PVOID allocation_base;
    DWORD allocation_protect;
    SIZE_T region_size;
    DWORD state;
    DWORD protect;
    DWORD type;
    uint64_t xmem_flags;
    DWORD tag_code;
    CHAR tag_fourcc[4];
};
static_assert(offsetof(XMemBasicInformation, region_size) == 0x18);
static_assert(offsetof(XMemBasicInformation, state) == 0x20);
static_assert(offsetof(XMemBasicInformation, type) == 0x28);
static_assert(offsetof(XMemBasicInformation, xmem_flags) == 0x30);
static_assert(offsetof(XMemBasicInformation, tag_code) == 0x38);
static_assert(offsetof(XMemBasicInformation, tag_fourcc) == 0x3C);
static_assert(sizeof(XMemBasicInformation) == 0x40);

/*
 * XMemVirtualQuery(Process, Address, Buffer), as the authorized GDK header declares it (#642). The
 * MEMORY_BASIC_INFORMATION part comes from VirtualQuery. XMemFlags is what XMemVirtualAlloc was
 * given for the reservation holding Address, and 0 for memory xmem did not reserve. The host has
 * no allocation tags, so TagCode and TagFourCC are 0. Only the title's own process is queried.
 */
BOOL WINAPI XMemVirtualQuery(HANDLE process, PVOID address, PVOID buffer) {
    if (!buffer) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    if (!is_current_process(process)) {
        SetLastError(ERROR_INVALID_HANDLE);
        return FALSE;
    }
    MEMORY_BASIC_INFORMATION region{};
    if (!VirtualQuery(address, &region, sizeof(region))) return FALSE;
    XMemBasicInformation out{};
    out.base_address = region.BaseAddress;
    out.allocation_base = region.AllocationBase;
    out.allocation_protect = region.AllocationProtect;
    out.region_size = region.RegionSize;
    out.state = region.State;
    out.protect = region.Protect;
    out.type = region.Type;
    if (region.State != MEM_FREE) lookup_flags(reinterpret_cast<uintptr_t>(address), &out.xmem_flags);
    std::memcpy(buffer, &out, sizeof(out));
    return TRUE;
}

/*
 * XMemTransferMemory(TransferType, TransferSize), as the authorized GDK header declares it (#642).
 * A size of 0 transfers nothing and succeeds. XMemTransferTitleToSystem (0) gives title memory,
 * rounded up to 2 MB, to the system: the title cap drops by that much when the title's free budget
 * covers it. Tools memory is not modelled (XMemIsToolsMemAvailable is FALSE), so
 * XMemTransferToolsToSystem (1) and XMemTransferToolsToTitle (2) fail with ERROR_NOT_SUPPORTED.
 */
BOOL WINAPI XMemTransferMemory(DWORD transfer_type, SIZE_T transfer_size) {
    constexpr DWORD title_to_system = 0;
    constexpr DWORD tools_to_title = 2;
    constexpr uint64_t unit = 2 * 1024 * 1024;
    if (transfer_type > tools_to_title) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    if (transfer_size == 0) return TRUE;
    char detail[128];
    if (transfer_type != title_to_system) {
        std::snprintf(detail, sizeof(detail), "type=%lu size=0x%llx refused: tools memory is not available",
                      static_cast<unsigned long>(transfer_type), static_cast<unsigned long long>(transfer_size));
        bx_log_emit(BX_LOG_WARN, "xmem", "transfer_memory", detail);
        SetLastError(ERROR_NOT_SUPPORTED);
        return FALSE;
    }
    if (transfer_size > std::numeric_limits<uint64_t>::max() - (unit - 1)) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    const uint64_t bytes = (static_cast<uint64_t>(transfer_size) + unit - 1) / unit * unit;
    std::lock_guard guard(usage_lock);
    if (!can_commit(bytes) && (!refresh_virtual_commits() || !can_commit(bytes))) {
        std::snprintf(detail, sizeof(detail), "title to system 0x%llx bytes refused: over the free title budget",
                      static_cast<unsigned long long>(bytes));
        bx_log_emit(BX_LOG_WARN, "xmem", "transfer_memory", detail);
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    transferred_to_system += bytes;
    std::snprintf(detail, sizeof(detail), "title to system 0x%llx bytes; title cap now 0x%llx",
                  static_cast<unsigned long long>(bytes), static_cast<unsigned long long>(title_limit()));
    bx_log_emit(BX_LOG_INFO, "xmem", "transfer_memory", detail);
    return TRUE;
}

BOOL WINAPI XMemGetWorkingSetStatistics(PVOID out_stats, SIZE_T stats_size) {
    if (!out_stats || stats_size < sizeof(bx_xmem_stats_t)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    std::lock_guard guard(usage_lock);
    if (!refresh_virtual_commits()) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    const bx_xmem_stats_t stats{title_limit(), heap_bytes + virtual_bytes + external_bytes, physical_bytes, peak_bytes};
    std::memset(out_stats, 0, stats_size);
    std::memcpy(out_stats, &stats, sizeof(stats));
    return TRUE;
}

BOOL WINAPI XMemIsToolsMemAvailable(void) {
    return FALSE;
}

void bx_xmem_get_internal_stats(bx_xmem_stats_t* out_stats) {
    if (!out_stats) return;
    if (!XMemGetWorkingSetStatistics(out_stats, sizeof(*out_stats))) {
        // The internal ABI has no error return. Preserve the most recent
        // accounting snapshot if refreshing it runs out of bookkeeping memory.
        std::lock_guard guard(usage_lock);
        *out_stats = {title_limit(), heap_bytes + virtual_bytes + external_bytes, physical_bytes, peak_bytes};
    }
}

int bx_xmem_try_charge_external(uint64_t bytes) {
    std::lock_guard guard(usage_lock);
    if (!can_commit(bytes)) {
        if (!refresh_virtual_commits()) {
            // Bookkeeping ran out of memory: not a budget decision, so say so.
            bx_log_emit(BX_LOG_ERROR, "xmem", "external_charge",
                        "refresh_virtual_commits failed; charge refused without a budget check");
            return 0;
        }
        if (!can_commit(bytes)) {
            return 0;
        }
    }
    external_bytes += bytes;
    update_peak();
    return 1;
}

void bx_xmem_release_charge_external(uint64_t bytes) {
    std::lock_guard guard(usage_lock);
    if (bytes > external_bytes) {
        // Refuse: zeroing would also drop other owners' outstanding charges.
        bx_log_emit(BX_LOG_ERROR, "xmem", "external_charge",
                    "release exceeds outstanding external charge; counter left unchanged");
        return;
    }
    external_bytes -= bytes;
}

} // extern "C"

namespace bx_xmem {

bool try_reserve_physical(uint64_t bytes) {
    std::lock_guard guard(usage_lock);
    if (!can_commit(bytes) && (!refresh_virtual_commits() || !can_commit(bytes))) {
        return false;
    }
    physical_bytes += bytes;
    update_peak();
    return true;
}

void release_physical(uint64_t bytes) {
    std::lock_guard guard(usage_lock);
    physical_bytes = physical_bytes >= bytes ? physical_bytes - bytes : 0;
}

} // namespace bx_xmem
