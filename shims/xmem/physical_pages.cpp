#include <windows.h>

#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <limits>
#include <map>
#include <utility>
#include <vector>
#include <new>

#include "bx_log.h"
#include "bx_xmem_internal.h"
#include "xmem_accounting.h"

namespace {
constexpr SIZE_T small_page = 64 * 1024;

struct PageBlock;

struct Page {
    PageBlock* block;
    bool allocated;
    bool releasing;
};

// One XMemAllocatePhysicalPages call: a single pagefile-backed section holding all its pages,
// page i at offset i * 64 KB. One section per call, not per page, keeps a title that asks for
// gigabytes at once (about 100,000 pages) within the host's open-file limit. A freed page stays
// backed by the section until every page of its block is freed.
struct PageBlock {
    ULONG_PTR first_tag;
    SIZE_T count;
    SIZE_T size;
    SIZE_T live;
    HANDLE section;
    Page* entries;
    PageBlock* next;
};

ULONG64 page_offset(const Page* page) {
    return static_cast<ULONG64>(page - page->block->entries) * small_page;
}

// A run of `pages` consecutive pages of one block (offsets page..page+pages-1), mapped as one view
// at `address`. A title maps its page pool in long runs; one view per run keeps the number of
// placeholder splits and MapViewOfFile3 calls (each a Wine server round trip) proportional to the
// runs, not the pages. Unmapping part of a run unmaps the view and maps the remaining sub-runs again.
struct View {
    Page* page;
    SIZE_T pages;
    BYTE* address;
    View* next;
    // Mapped into an XMEM_MAPPABLE reservation: unmapping restores the placeholder so the
    // range stays reserved and can be mapped again.
    bool preserve;
};

uintptr_t view_begin(const View* view) { return reinterpret_cast<uintptr_t>(view->address); }
uintptr_t view_end(const View* view) { return view_begin(view) + view->pages * small_page; }
bool follows(const Page* before, const Page* after) {
    return after->block == before->block && after == before + 1;
}

// An XMemVirtualAlloc(MEM_RESERVE, XMEM_MAPPABLE) range, held as a placeholder.
struct Reservation {
    uintptr_t begin;
    uintptr_t end;
    SIZE_T page;
    DWORD protect;
    Reservation* next;
};

SRWLOCK memory_lock = SRWLOCK_INIT;
PageBlock* blocks = nullptr;
View* views = nullptr;
Reservation* reservations = nullptr;
// Page tags are physical page numbers, which count 4 KiB frames: a 64 KiB page's number is a
// multiple of 16. Titles rely on that: the target build keeps a page as the 21-bit `number >> 4`
// and rebuilds it with `<< 4`, so consecutive numbers per 64 KiB page made sixteen pages collapse
// into one. Each allocation also starts on a kTagAlignment boundary, so a title rounding its first
// number down to a large page stays inside it; 0 stays unused, and every number fits the 25 bits
// (21 + 4) the title keeps.
constexpr ULONG_PTR kFramesPerPage = small_page / 4096;   // 16
constexpr ULONG_PTR kTagAlignment = 0x1000;              // 256 pages = 16 MB, in frames
constexpr ULONG_PTR kTagLimit = ULONG_PTR{1} << 25;

// The first kTagAlignment-aligned number from which `frames` frames are free of every live block's
// numbers, or 0 when none is left below kTagLimit. A block's numbers stay taken until all its pages
// are freed (the block is deleted), so freed numbers are reused (#768).
ULONG_PTR find_free_tags(PageBlock* list, ULONG_PTR frames) {
    std::vector<std::pair<ULONG_PTR, ULONG_PTR>> taken;
    for (PageBlock* block = list; block; block = block->next) {
        taken.emplace_back(block->first_tag, block->first_tag + block->count * kFramesPerPage);
    }
    std::sort(taken.begin(), taken.end());
    ULONG_PTR candidate = kTagAlignment;
    for (const auto& [first, end] : taken) {
        if (candidate <= kTagLimit && frames <= kTagLimit - candidate && candidate + frames <= first) break;
        if (end > candidate) candidate = (end + kTagAlignment - 1) & ~(kTagAlignment - 1);
    }
    return candidate <= kTagLimit && frames <= kTagLimit - candidate ? candidate : 0;
}

// XMemAllocatePhysicalPages flags (authorized GDK documentation): 2 MB clusters, and the four
// memory-bandwidth values, which only the Series X Advanced memory mode uses.
// XMEM_2MB_CLUSTERS is MEM_2MB_PAGES; MEM_64K_PAGES is MEM_2MB_PAGES | MEM_PHYSICAL (authorized GDK
// headers). Public samples pass MEM_64K_PAGES for 64 KB pages, so both bits together mean 64 KB
// pages, and the 2 MB bit alone means 2 MB clusters.
constexpr uint64_t xmem_2mb_clusters = 0x20000000;
constexpr uint64_t mem_physical = 0x00400000;
constexpr uint64_t mem_64k_pages = xmem_2mb_clusters | mem_physical;
constexpr uint64_t xmem_bandwidth_bits = 0x380;

struct Lock {
    Lock() { AcquireSRWLockExclusive(&memory_lock); }
    ~Lock() { ReleaseSRWLockExclusive(&memory_lock); }
};

using ReservePlaceholder = PVOID (WINAPI*)(HANDLE, PVOID, SIZE_T, ULONG, ULONG,
                                           MEM_EXTENDED_PARAMETER*, ULONG);
using ReplacePlaceholder = PVOID (WINAPI*)(HANDLE, HANDLE, PVOID, ULONG64, SIZE_T, ULONG,
                                           ULONG, MEM_EXTENDED_PARAMETER*, ULONG);
using UnmapPreserving = BOOL (WINAPI*)(HANDLE, PVOID, ULONG);

struct PlaceholderApi {
    HMODULE kernel = GetModuleHandleW(L"kernelbase.dll");
    ReservePlaceholder reserve = resolve<ReservePlaceholder>("VirtualAlloc2");
    ReplacePlaceholder replace = resolve<ReplacePlaceholder>("MapViewOfFile3");
    UnmapPreserving unmap = resolve<UnmapPreserving>("UnmapViewOfFile2");

    template<class Function>
    Function resolve(const char* name) const {
        return reinterpret_cast<Function>(reinterpret_cast<void*>(GetProcAddress(kernel, name)));
    }
};

const PlaceholderApi& placeholder_api() {
    static const PlaceholderApi api;
    return api;
}

// The reservation holding all of [begin, end), or nullptr.
Reservation* find_reservation(uintptr_t begin, uintptr_t end) {
    for (Reservation* r = reservations; r; r = r->next) {
        if (begin >= r->begin && end <= r->end && begin < end) return r;
    }
    return nullptr;
}

Page* find_page(ULONG_PTR tag) {
    for (PageBlock* block = blocks; block; block = block->next) {
        if (tag >= block->first_tag && (tag - block->first_tag) % kFramesPerPage == 0 &&
            (tag - block->first_tag) / kFramesPerPage < block->count) {
            Page* page = &block->entries[(tag - block->first_tag) / kFramesPerPage];
            return page->allocated ? page : nullptr;
        }
    }
    return nullptr;
}

ULONG_PTR page_tag(const Page* page) {
    return page->block->first_tag + static_cast<ULONG_PTR>(page - page->block->entries) * kFramesPerPage;
}

void delete_block(PageBlock* block) {
    if (block->section) CloseHandle(block->section);
    delete[] block->entries;
    delete block;
}

void destroy_views(View* first) {
    while (first) {
        View* next = first->next;
        delete first;
        first = next;
    }
}

bool valid_span(PVOID base, SIZE_T count, SIZE_T size) {
    const auto address = reinterpret_cast<uintptr_t>(base);
    return size && count && address % size == 0
        && count <= (std::numeric_limits<uintptr_t>::max() - address) / size;
}

bool remove_view(View** link) {
    View* view = *link;
    const bool unmapped = view->preserve
        ? placeholder_api().unmap && placeholder_api().unmap(GetCurrentProcess(), view->address,
                                                             MEM_PRESERVE_PLACEHOLDER)
        : UnmapViewOfFile(view->address) != 0;
    if (!unmapped) return false;
    *link = view->next;
    delete view;
    return true;
}

// Require every page slot in [base, base + count * size) to be actively mapped
// with matching page size before unmapping; empty or partial spans fail without
// modifying any existing views.
PVOID unmap_span(BYTE* base, SIZE_T count, SIZE_T size) {
    if (!base) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    const auto begin = reinterpret_cast<uintptr_t>(base);
    const auto end = begin + count * size;

    SIZE_T matched = 0;
    for (const View* view = views; view; view = view->next) {
        if (view_begin(view) >= begin && view_end(view) <= end && view->page->block->size == size) {
            matched += view->pages;
        }
    }
    if (matched != count) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }

    for (View** link = &views; *link;) {
        View* view = *link;
        if (view_begin(view) >= begin && view_end(view) <= end && view->page->block->size == size) {
            if (!remove_view(link)) return nullptr;
        } else {
            link = &view->next;
        }
    }
    return base;
}

// Builds one unlinked View per tag, in order, after checking that every tag names a live page.
bool build_views(const ULONG_PTR* tags, SIZE_T count, bool preserve, View** out) {
    View* first = nullptr;
    View** tail = &first;
    for (SIZE_T i = 0; i < count; ++i) {
        Page* page = find_page(tags[i]);
        if (!page) {
            destroy_views(first);
            SetLastError(ERROR_INVALID_PARAMETER);
            return false;
        }
        auto* view = new (std::nothrow) View{page, 1, nullptr, nullptr, preserve};
        if (!view) {
            destroy_views(first);
            SetLastError(ERROR_NOT_ENOUGH_MEMORY);
            return false;
        }
        *tail = view;
        tail = &view->next;
    }
    *out = first;
    return true;
}

void publish(View* pending) {
    while (pending) {
        View* next = pending->next;
        pending->next = views;
        views = pending;
        pending = next;
    }
}

// Maps the run [first, first + pages) at `address` inside a reservation. The range may cover one
// placeholder or several (left by earlier mappings); each placeholder piece inside it is split out
// where it extends past the range and replaced with one view, so a range inside one placeholder
// becomes one view. Returns the unlinked chain of views (through `next`) and its tail in *tail,
// or nullptr with the error set and nothing mapped.
View* map_run(Page* first, SIZE_T pages, BYTE* address, DWORD protect, View** tail = nullptr) {
    const PlaceholderApi& api = placeholder_api();
    const uintptr_t begin = reinterpret_cast<uintptr_t>(address);
    const uintptr_t end = begin + pages * small_page;
    View* head = nullptr;
    View** link = &head;
    View* last = nullptr;
    for (uintptr_t at = begin; at < end;) {
        MEMORY_BASIC_INFORMATION region{};
        uintptr_t piece_end = end;
        if (VirtualQuery(reinterpret_cast<void*>(at), &region, sizeof(region)) && region.State == MEM_RESERVE) {
            const uintptr_t region_end = reinterpret_cast<uintptr_t>(region.BaseAddress) + region.RegionSize;
            if (region_end < piece_end) piece_end = region_end;
        }
        const SIZE_T piece_pages = (piece_end - at) / small_page;
        Page* piece_first = first + (at - begin) / small_page;
        auto* view = new (std::nothrow) View{piece_first, piece_pages, reinterpret_cast<BYTE*>(at), nullptr, true};
        if (!view) SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        if (view) VirtualFree(reinterpret_cast<void*>(at), piece_end - at, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
        if (!view || !api.replace(first->block->section, GetCurrentProcess(), reinterpret_cast<void*>(at),
                                  page_offset(piece_first), piece_end - at, MEM_REPLACE_PLACEHOLDER, protect,
                                  nullptr, 0)) {
            const DWORD error = GetLastError();
            delete view;
            while (head) {
                View* next = head->next;
                api.unmap(GetCurrentProcess(), head->address, MEM_PRESERVE_PLACEHOLDER);
                delete head;
                head = next;
            }
            SetLastError(error);
            return nullptr;
        }
        *link = view;
        link = &view->next;
        last = view;
        at = piece_end;
    }
    if (tail) *tail = last;
    return head;
}

// The protection of the reservation holding `view` (the view was mapped with it).
DWORD view_protect(const View* view) {
    const Reservation* r = find_reservation(view_begin(view), view_end(view));
    return r ? r->protect : PAGE_READWRITE;
}

// Unmaps the pages of *link for which removed(page, page_address) is true. A view losing every
// page is removed; one losing some (only in a reservation) is unmapped and its remaining sub-runs
// are mapped again in its place. On return *link is the first view after the ones handled.
template <class Removed>
bool drop_pages(View**& link, Removed removed) {
    View* view = *link;
    SIZE_T gone = 0;
    for (SIZE_T i = 0; i < view->pages; ++i) gone += removed(view->page + i, view_begin(view) + i * small_page);
    if (gone == 0) {
        link = &view->next;
        return true;
    }
    if (gone == view->pages) return remove_view(link);
    if (!view->preserve) {   // a span mapped without a reservation is unmapped as a whole
        SetLastError(ERROR_INVALID_PARAMETER);
        return false;
    }
    const DWORD protect = view_protect(view);
    Page* first = view->page;
    const SIZE_T pages = view->pages;
    BYTE* address = view->address;
    if (!remove_view(link)) return false;
    for (SIZE_T i = 0; i < pages;) {
        if (removed(first + i, reinterpret_cast<uintptr_t>(address) + i * small_page)) {
            ++i;
            continue;
        }
        SIZE_T j = i + 1;
        while (j < pages && !removed(first + j, reinterpret_cast<uintptr_t>(address) + j * small_page)) ++j;
        View* kept_tail = nullptr;
        View* kept = map_run(first + i, j - i, address + i * small_page, protect, &kept_tail);
        if (!kept) {
            char detail[128];
            std::snprintf(detail, sizeof(detail), "remapping %llu kept pages after a partial unmap failed error=%lu",
                          static_cast<unsigned long long>(j - i), static_cast<unsigned long>(GetLastError()));
            bx_log_emit(BX_LOG_ERROR, "xmem", "physical_remap_failed", detail);
            return false;
        }
        kept_tail->next = *link;
        *link = kept;
        link = &kept_tail->next;
        i = j;
    }
    return true;
}

// Unmaps every mapped page in [begin, end). Views in a reservation keep its placeholder.
bool unmap_range(uintptr_t begin, uintptr_t end) {
    for (View** link = &views; *link;) {
        View* view = *link;
        if (view_end(view) <= begin || view_begin(view) >= end) {
            link = &view->next;
            continue;
        }
        if (!drop_pages(link, [&](const Page*, uintptr_t at) { return at >= begin && at < end; })) return false;
    }
    return true;
}

// Maps `count` pages (any order, duplicates allowed) at consecutive slots from `address`, one view
// per run of consecutive pages of one block. On failure nothing stays mapped and the error is set.
bool map_pages(Page* const* pages, SIZE_T count, BYTE* address, DWORD protect) {
    View* done = nullptr;
    for (SIZE_T i = 0; i < count;) {
        SIZE_T j = i + 1;
        while (j < count && follows(pages[j - 1], pages[j])) ++j;
        View* view_tail = nullptr;
        View* view = map_run(pages[i], j - i, address + i * small_page, protect, &view_tail);
        if (!view) {
            const DWORD error = GetLastError();
            while (done) {
                View* next = done->next;
                placeholder_api().unmap(GetCurrentProcess(), done->address, MEM_PRESERVE_PLACEHOLDER);
                delete done;
                done = next;
            }
            SetLastError(error);
            return false;
        }
        view_tail->next = done;
        done = view;
        i = j;
    }
    publish(done);
    return true;
}

// XMemMapPhysicalPages into an XMEM_MAPPABLE reservation. Pages already mapped in the range are
// unmapped first; a NULL `tags` only unmaps. Duplicate tags alias one page at several offsets.
PVOID map_reserved(Reservation* reservation, BYTE* base, SIZE_T count, const ULONG_PTR* tags) {
    if (reservation->page != small_page) {
        BX_STUB_LOG("xmem.dll", "XMemMapPhysicalPages(MEM_2MB_PAGES)");
        SetLastError(ERROR_NOT_SUPPORTED);
        return nullptr;
    }
    const auto begin = reinterpret_cast<uintptr_t>(base);
    Page** pages = nullptr;
    if (tags) {
        pages = new (std::nothrow) Page*[count];
        if (!pages) {
            SetLastError(ERROR_NOT_ENOUGH_MEMORY);
            return nullptr;
        }
        for (SIZE_T i = 0; i < count; ++i) {
            pages[i] = find_page(tags[i]);
            if (!pages[i]) {
                delete[] pages;
                SetLastError(ERROR_INVALID_PARAMETER);
                return nullptr;
            }
        }
    }
    if (!unmap_range(begin, begin + count * small_page)) {
        const DWORD error = GetLastError();
        delete[] pages;
        SetLastError(error);
        return nullptr;
    }
    if (pages) {
        const bool mapped = map_pages(pages, count, base, reservation->protect);
        const DWORD error = GetLastError();
        delete[] pages;
        if (!mapped) {
            SetLastError(error);
            return nullptr;
        }
    }
    return base;
}

// BetterXen extension, used by synthetic fixtures: with no address, reserve a fresh
// placeholder of `count` pages and map `tags` into it. Unmapping such a span frees it.
PVOID map_unreserved(SIZE_T count, const ULONG_PTR* tags) {
    const PlaceholderApi& api = placeholder_api();
    View* pending = nullptr;
    if (!build_views(tags, count, false, &pending)) return nullptr;

    MEM_ADDRESS_REQUIREMENTS requirements{};
    requirements.Alignment = small_page;
    MEM_EXTENDED_PARAMETER alignment{};
    alignment.Type = MemExtendedParameterAddressRequirements;
    alignment.Pointer = &requirements;
    auto* base = static_cast<BYTE*>(api.reserve(nullptr, nullptr, count * small_page,
        MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, &alignment, 1));
    if (!base) {
        const DWORD error = GetLastError();
        destroy_views(pending);
        SetLastError(error);
        return nullptr;
    }

    BYTE* cursor = base;
    SIZE_T remaining = count;
    View* view = pending;
    for (; view; view = view->next, cursor += small_page, --remaining) {
        const bool split = remaining > 1;
        if (split && !VirtualFree(cursor, small_page, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER)) break;
        if (!api.replace(view->page->block->section, GetCurrentProcess(), cursor, page_offset(view->page), small_page,
                         MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, nullptr, 0)) {
            const DWORD error = GetLastError();
            if (split) VirtualFree(cursor + small_page, 0, MEM_RELEASE);
            SetLastError(error);
            break;
        }
        view->address = cursor;
    }

    if (view) {
        const DWORD error = GetLastError();
        VirtualFree(cursor, 0, MEM_RELEASE);
        for (View* completed = pending; completed != view; completed = completed->next) {
            UnmapViewOfFile(completed->address);
        }
        destroy_views(pending);
        SetLastError(error);
        return nullptr;
    }
    publish(pending);
    return base;
}

bool have_placeholder_api() {
    const PlaceholderApi& api = placeholder_api();
    if (api.reserve && api.replace && api.unmap) return true;
    BX_STUB_LOG("xmem.dll", "MapViewOfFile3");
    SetLastError(ERROR_CALL_NOT_IMPLEMENTED);
    return false;
}
} // namespace

namespace bx_xmem {

PVOID reserve_placeholder(PVOID address, SIZE_T size, uintptr_t highest) {
    const PlaceholderApi& api = placeholder_api();
    if (!have_placeholder_api()) return nullptr;
    const auto requested = reinterpret_cast<uintptr_t>(address);
    const uintptr_t begin = requested - requested % small_page;
    if (!size || size > std::numeric_limits<uintptr_t>::max() - requested - small_page) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    const uintptr_t end = (requested + size + small_page - 1) / small_page * small_page;
    MEM_ADDRESS_REQUIREMENTS requirements{};
    requirements.Alignment = small_page;
    requirements.HighestEndingAddress = highest ? reinterpret_cast<PVOID>(highest) : nullptr;
    MEM_EXTENDED_PARAMETER parameter{};
    parameter.Type = MemExtendedParameterAddressRequirements;
    parameter.Pointer = &requirements;
    return api.reserve(GetCurrentProcess(), begin ? reinterpret_cast<PVOID>(begin) : nullptr, end - begin,
                       MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, begin ? nullptr : &parameter,
                       begin ? 0 : 1);
}

PVOID reserve_mappable(PVOID address, SIZE_T size, SIZE_T page, DWORD protect, bool adopt, uintptr_t highest) {
    const PlaceholderApi& api = placeholder_api();
    const auto requested = reinterpret_cast<uintptr_t>(address);
    if (!have_placeholder_api()) return nullptr;
    if (adopt && (!address || requested % page != 0 || size % page != 0)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    if (!size || size > std::numeric_limits<uintptr_t>::max() - requested - page) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    // A reservation's base rounds down to its page size and its end rounds up.
    const uintptr_t begin = requested - requested % page;
    const uintptr_t end = (requested + size + page - 1) / page * page;

    MEM_ADDRESS_REQUIREMENTS requirements{};
    requirements.Alignment = page;
    requirements.HighestEndingAddress = highest ? reinterpret_cast<PVOID>(highest) : nullptr;
    MEM_EXTENDED_PARAMETER alignment{};
    alignment.Type = MemExtendedParameterAddressRequirements;
    alignment.Pointer = &requirements;
    auto* reservation = new (std::nothrow) Reservation{};
    if (!reservation) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return nullptr;
    }
    PVOID base = nullptr;
    if (adopt) {
        // MEM_REPLACE_PLACEHOLDER: the title split this range out of its own placeholder; it
        // stays as it is and becomes mappable.
        MEMORY_BASIC_INFORMATION region{};
        if (!VirtualQuery(address, &region, sizeof(region)) || region.State != MEM_RESERVE
            || reinterpret_cast<uintptr_t>(region.BaseAddress) != requested || region.RegionSize < size) {
            delete reservation;
            SetLastError(ERROR_INVALID_ADDRESS);
            return nullptr;
        }
        base = address;
    } else {
        base = api.reserve(GetCurrentProcess(), begin ? reinterpret_cast<PVOID>(begin) : nullptr,
                           end - begin, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS,
                           begin ? nullptr : &alignment, begin ? 0 : 1);
    }
    if (!base) {
        delete reservation;
        return nullptr;
    }

    Lock lock;
    const auto b = reinterpret_cast<uintptr_t>(base);
    // A range the title released with VirtualFree may come back: drop stale records over it.
    for (Reservation** link = &reservations; *link;) {
        if ((*link)->begin < b + (end - begin) && b < (*link)->end) {
            Reservation* stale = *link;
            *link = stale->next;
            delete stale;
        } else {
            link = &(*link)->next;
        }
    }
    *reservation = {b, b + (end - begin), page, protect, reservations};
    reservations = reservation;
    return base;
}

} // namespace bx_xmem

// Diagnostics (off unless BX_XMEM_TRACE=1): one line per map call (address, count, first and last
// tag; Scatter: first and last slot too), up to 4000 calls.
bool xmem_trace_on() {
    static const bool on = [] {
        char v[4];
        const DWORD n = GetEnvironmentVariableA("BX_XMEM_TRACE", v, sizeof(v));
        return n > 0 && n < sizeof(v) && v[0] == '1';
    }();
    return on;
}
void trace_map(const char* kind, const void* first_address, const void* last_address, ULONG_PTR count,
               const ULONG_PTR* tags) {
    static LONG traced = 0;
    if (!xmem_trace_on() || InterlockedIncrement(&traced) > 4000) return;
    char detail[200];
    std::snprintf(detail, sizeof(detail), "%s va=%p..%p count=%llu tags=%llx..%llx", kind, first_address, last_address,
                  static_cast<unsigned long long>(count), tags ? static_cast<unsigned long long>(tags[0]) : 0ull,
                  tags ? static_cast<unsigned long long>(tags[count - 1]) : 0ull);
    bx_log_emit(BX_LOG_INFO, "xmem", "map_trace", detail);
}

// Authorized GDK documentation: XMemAllocatePhysicalPages(XMemFlags, NumberOfPages,
// PageArray), in 64 KB pages. XMEM_2MB_CLUSTERS is not implemented.
extern "C" BOOL WINAPI XMemAllocatePhysicalPages(uint64_t flags, PULONG_PTR num_pages,
                                               PULONG_PTR page_array) {
    if ((flags & mem_64k_pages) == mem_64k_pages) flags &= ~mem_64k_pages;   // 64 KB pages: the default
    if ((flags & ~(xmem_2mb_clusters | xmem_bandwidth_bits)) != 0 || !num_pages || !page_array) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    // The GDK succeeds a zero-page allocation: a title probes the count through one
    // call by requesting 0 pages and asserting TRUE and that the count is unchanged.
    // Nothing is allocated and nothing written, so page_array is untouched.
    if (*num_pages == 0) return TRUE;
    if (!valid_span(nullptr, *num_pages, small_page)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    if (flags & xmem_2mb_clusters) {
        BX_STUB_LOG("xmem.dll", "XMemAllocatePhysicalPages(XMEM_2MB_CLUSTERS)");
        SetLastError(ERROR_NOT_SUPPORTED);
        return FALSE;
    }
    const SIZE_T size = small_page;

    Lock lock;
    const SIZE_T count = *num_pages;
    const ULONG_PTR first_tag = count <= kTagLimit / kFramesPerPage ? find_free_tags(blocks, count * kFramesPerPage) : 0;
    if (!first_tag
        || count > std::numeric_limits<SIZE_T>::max() / sizeof(Page)
        || count > std::numeric_limits<uint64_t>::max() / size) {
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    const uint64_t total_bytes = static_cast<uint64_t>(count) * size;
    if (!bx_xmem::try_reserve_physical(total_bytes)) {
        char detail[128];
        std::snprintf(detail, sizeof(detail), "XMemAllocatePhysicalPages flags=0x%llx pages=%llu exceeds the physical budget",
                      static_cast<unsigned long long>(flags), static_cast<unsigned long long>(count));
        bx_log_emit(BX_LOG_WARN, "xmem", "physical_budget_exceeded", detail);
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }

    auto* entries = new (std::nothrow) Page[count]{};
    if (!entries) {
        bx_xmem::release_physical(total_bytes);
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    const HANDLE section = CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE,
                                              static_cast<DWORD>(total_bytes >> 32),
                                              static_cast<DWORD>(total_bytes & 0xFFFFFFFFu), nullptr);
    if (!section) {
        const DWORD error = GetLastError();
        char detail[128];
        std::snprintf(detail, sizeof(detail), "CreateFileMappingW for %llu pages failed error=%lu",
                      static_cast<unsigned long long>(count), static_cast<unsigned long>(error));
        bx_log_emit(BX_LOG_WARN, "xmem", "physical_pages_failed", detail);
        delete[] entries;
        bx_xmem::release_physical(total_bytes);
        SetLastError(error);
        return FALSE;
    }
    auto* block = new (std::nothrow) PageBlock{first_tag, count, size, count, section, entries, blocks};
    if (!block) {
        CloseHandle(section);
        delete[] entries;
        bx_xmem::release_physical(total_bytes);
        SetLastError(ERROR_NOT_ENOUGH_MEMORY);
        return FALSE;
    }
    for (SIZE_T i = 0; i < count; ++i) entries[i] = {block, true, false};

    blocks = block;
    for (SIZE_T i = 0; i < count; ++i) page_array[i] = first_tag + i * kFramesPerPage;
    std::fprintf(stderr, "[xmem-dbg] alloc count=%llu first_tag=%#llx bytes=%#llx\n",
                 (unsigned long long)count, (unsigned long long)first_tag,
                 (unsigned long long)total_bytes);
    if (xmem_trace_on()) {
        char detail[160];
        std::snprintf(detail, sizeof(detail), "allocate flags=0x%llx count=%llu tags=%llx..%llx",
                      static_cast<unsigned long long>(flags), static_cast<unsigned long long>(count),
                      static_cast<unsigned long long>(first_tag),
                      static_cast<unsigned long long>(first_tag + (count - 1) * kFramesPerPage));
        bx_log_emit(BX_LOG_INFO, "xmem", "alloc_trace", detail);
    }
    return TRUE;
}

// XMemFreePhysicalPages(NumberOfPages, PageArray). The GDK declares PageArray _In_reads_, so it is
// never written. Unknown or duplicate tags fail with ERROR_INVALID_PARAMETER without changing
// live views.
extern "C" BOOL WINAPI XMemFreePhysicalPages(ULONG_PTR count, PULONG_PTR page_array) {
    if (xmem_trace_on() && page_array && count) {
        char detail[160];
        std::snprintf(detail, sizeof(detail), "free count=%llu tags=%llx..%llx", static_cast<unsigned long long>(count),
                      static_cast<unsigned long long>(page_array[0]), static_cast<unsigned long long>(page_array[count - 1]));
        bx_log_emit(BX_LOG_INFO, "xmem", "free_trace", detail);
    }
    if (!page_array || !valid_span(nullptr, count, small_page)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }

    Lock lock;
    SIZE_T validated = 0;
    for (; validated < count; ++validated) {
        Page* page = find_page(page_array[validated]);
        if (!page || page->releasing) break;
        page->releasing = true;
    }
    if (validated != count) {
        for (SIZE_T i = 0; i < validated; ++i) find_page(page_array[i])->releasing = false;
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }

    for (View** link = &views; *link;) {
        if (!drop_pages(link, [](const Page* page, uintptr_t) { return page->releasing; })) {
            const DWORD error = GetLastError();
            for (SIZE_T i = 0; i < count; ++i) find_page(page_array[i])->releasing = false;
            SetLastError(error);
            return FALSE;
        }
    }

    for (SIZE_T i = 0; i < count; ++i) {
        Page* page = find_page(page_array[i]);
        page->allocated = false;
        --page->block->live;
    }
    for (PageBlock** link = &blocks; *link;) {
        PageBlock* block = *link;
        if (block->live) {
            link = &block->next;
        } else {
            *link = block->next;
            delete_block(block);
        }
    }
    bx_xmem::release_physical(static_cast<uint64_t>(count) * small_page);
    return TRUE;
}

// XMemMapPhysicalPages(VirtualAddress, NumberOfPages, PageArray). The address must lie in an
// XMemVirtualAlloc(MEM_RESERVE | MEM_64K_PAGES, XMEM_MAPPABLE) reservation. A NULL address is a
// BetterXen extension (see map_unreserved); a span mapped that way is unmapped as a whole.
extern "C" PVOID WINAPI XMemMapPhysicalPages(PVOID address, ULONG_PTR count, PULONG_PTR page_array) {
    std::fprintf(stderr, "[xmem-dbg] map addr=%p count=%llu first=%#llx last=%#llx\n", address,
                 (unsigned long long)count,
                 (unsigned long long)(page_array ? page_array[0] : 0),
                 (unsigned long long)(page_array && count ? page_array[count - 1] : 0));
    if (count) trace_map("map", address, static_cast<BYTE*>(address) + (count - 1) * small_page, count, page_array);
    if (!valid_span(address, count, small_page)) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    if (!have_placeholder_api()) return nullptr;
    Lock lock;
    auto* base = static_cast<BYTE*>(address);
    const auto begin = reinterpret_cast<uintptr_t>(address);
    if (address) {
        if (Reservation* reservation = find_reservation(begin, begin + count * small_page)) {
            return map_reserved(reservation, base, count, page_array);
        }
        if (!page_array) return unmap_span(base, count, small_page);
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    if (!page_array) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return nullptr;
    }
    return map_unreserved(count, page_array);
}

// XMemMapPhysicalPagesScatter(VirtualAddressArray, NumberOfPages, PageArray): parallel arrays of
// 64 KB slots in XMEM_MAPPABLE reservations and page tags. A NULL `page_array`, or a 0 tag,
// unmaps the slot. All entries are checked before any is changed.
static BOOL scatter_impl(PVOID* addresses, ULONG_PTR count, PULONG_PTR page_array);

extern "C" BOOL WINAPI XMemMapPhysicalPagesScatter(PVOID* addresses, ULONG_PTR count,
                                                  PULONG_PTR page_array) {
    std::fprintf(stderr, "[xmem-dbg] scatter count=%llu first_addr=%p last_addr=%p first_tag=%#llx last_tag=%#llx\n",
                 (unsigned long long)count,
                 count ? (void*)addresses[0] : nullptr,
                 count ? (void*)addresses[count - 1] : nullptr,
                 (unsigned long long)(page_array ? page_array[0] : 0),
                 (unsigned long long)(page_array && count ? page_array[count - 1] : 0));
    const BOOL ok = scatter_impl(addresses, count, page_array);
    if (!ok) {
        const DWORD error = GetLastError();
        static LONG logged = 0;
        if (InterlockedIncrement(&logged) <= 32) {
            // The first entry that is not a mappable 64 KB slot or names an unknown page.
            ULONG_PTR bad = count;
            for (ULONG_PTR k = 0; addresses && k < count; ++k) {
                const auto slot = reinterpret_cast<uintptr_t>(addresses[k]);
                Lock lock;
                const bool slot_ok = slot % small_page == 0 && find_reservation(slot, slot + small_page);
                const bool page_ok = !page_array || !page_array[k] || find_page(page_array[k]);
                if (!slot_ok || !page_ok) { bad = k; break; }
            }
            char detail[200];
            std::snprintf(detail, sizeof(detail), "scatter of %llu slots failed error=%lu; first bad entry %llu: slot %p tag 0x%llx",
                          static_cast<unsigned long long>(count), static_cast<unsigned long>(error),
                          static_cast<unsigned long long>(bad), bad < count ? addresses[bad] : nullptr,
                          bad < count && page_array ? static_cast<unsigned long long>(page_array[bad]) : 0ull);
            bx_log_emit(BX_LOG_WARN, "xmem", "scatter_failed", detail);
        }
        SetLastError(error);
    }
    return ok;
}

static BOOL scatter_impl(PVOID* addresses, ULONG_PTR count, PULONG_PTR page_array) {
    if (addresses && count) trace_map("scatter", addresses[0], addresses[count - 1], count, page_array);
    if (!addresses || !count) {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }
    if (!have_placeholder_api()) return FALSE;
    Lock lock;
    for (ULONG_PTR i = 0; i < count; ++i) {
        const auto slot = reinterpret_cast<uintptr_t>(addresses[i]);
        Reservation* reservation = slot % small_page == 0 ? find_reservation(slot, slot + small_page) : nullptr;
        if (!reservation || (page_array && page_array[i] && !find_page(page_array[i]))) {
            SetLastError(ERROR_INVALID_PARAMETER);
            return FALSE;
        }
        if (reservation->page != small_page) {
            BX_STUB_LOG("xmem.dll", "XMemMapPhysicalPagesScatter(MEM_2MB_PAGES)");
            SetLastError(ERROR_NOT_SUPPORTED);
            return FALSE;
        }
    }
    // Entries whose slots and pages both advance by one form a run, unmapped and mapped at once.
    for (ULONG_PTR i = 0; i < count;) {
        auto* slot = static_cast<BYTE*>(addresses[i]);
        const auto begin = reinterpret_cast<uintptr_t>(slot);
        const ULONG_PTR tag = page_array ? page_array[i] : 0;
        const Reservation* reservation = find_reservation(begin, begin + small_page);
        ULONG_PTR j = i + 1;
        while (j < count && reinterpret_cast<uintptr_t>(addresses[j]) == begin + (j - i) * small_page &&
               find_reservation(begin, begin + (j - i + 1) * small_page) == reservation &&
               (tag ? page_array[j] == tag + (j - i) * kFramesPerPage && find_page(page_array[j]) &&
                          follows(find_page(page_array[j - 1]), find_page(page_array[j]))
                    : !(page_array && page_array[j]))) {
            ++j;
        }
        if (!unmap_range(begin, begin + (j - i) * small_page)) return FALSE;
        if (tag) {
            View* view = map_run(find_page(tag), j - i, slot, reservation->protect);
            if (!view) return FALSE;
            publish(view);
        }
        i = j;
    }
    return TRUE;
}

extern "C" int bx_xmem_query_region(uint64_t va, bx_xmem_region_info_t* out_info) {
    if (!out_info) return 0;

    Lock lock;
    for (const View* view = views; view; view = view->next) {
        if (va >= view_begin(view) && va < view_end(view)) {
            // Reported per 64 KB page, as when every page had its own view.
            const SIZE_T index = (va - view_begin(view)) / small_page;
            const uintptr_t base = view_begin(view) + index * small_page;
            const SIZE_T size = view->page->block->size;
            MEMORY_BASIC_INFORMATION region{};
            if (!VirtualQuery(reinterpret_cast<void*>(base), &region, sizeof(region))
                || region.AllocationBase != view->address || region.Type != MEM_MAPPED) {
                return 0;
            }
            *out_info = {base, size, size, region.Protect, region.Type, page_tag(view->page + index)};
            return 1;
        }
    }
    return 0;
}
