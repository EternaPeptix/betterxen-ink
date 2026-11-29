#include <windows.h>
#include <unknwn.h>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <new>

#include "bx_log.h"

namespace {
// IAcpHal (authorized GDK documentation; slot order derived from it): not a COM interface. Its
// six methods are Connect(numCommands, numMessages), Disconnect(), SubmitCommand(command,
// commandId, audioFrame, data, notification), PopMessage(ACP_MESSAGE*), GetNumMessages() and
// Release(). BetterXen has no audio control processor: commands are accepted and logged once,
// and no message ever arrives.
class AcpHal {
    UINT32 commands_ = 0, messages_ = 0;
    bool connected_ = false;
public:
    virtual HRESULT WINAPI Connect(UINT32 num_commands, UINT32 num_messages) {
        if (connected_) return HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED);
        commands_ = num_commands;
        messages_ = num_messages;
        connected_ = true;
        char detail[96];
        std::snprintf(detail, sizeof(detail), "commands=%u messages=%u (no ACP processing)", num_commands, num_messages);
        bx_log_emit(BX_LOG_INFO, "acphal", "connect", detail);
        return S_OK;
    }
    virtual HRESULT WINAPI Disconnect() {
        connected_ = false;
        return S_OK;
    }
    virtual HRESULT WINAPI SubmitCommand(UINT32 command, UINT64, UINT32, const void*, UINT32) {
        if (!connected_) return E_UNEXPECTED;
        static LONG logged = 0;
        if (InterlockedIncrement(&logged) == 1) {
            char detail[96];
            std::snprintf(detail, sizeof(detail), "first command type %u accepted; ACP commands are not processed", command);
            bx_log_emit(BX_LOG_WARN, "acphal", "submit_command", detail);
        }
        return S_OK;
    }
    virtual bool WINAPI PopMessage(void*) { return false; }
    virtual UINT32 WINAPI GetNumMessages() { return 0; }
    virtual void WINAPI Release() { delete this; }
    virtual ~AcpHal() = default;
};

// Sorted synthetic address ranges. Zero is reserved for failed lookups.
struct Allocation {
    uintptr_t va;
    uint32_t base, size;
    Allocation* next;
};
Allocation* allocations;
std::mutex heap_lock;
uint64_t capacity = 0;
uint64_t used = 0;
bool heap_created = false;
}

extern "C" {

HRESULT WINAPI AcpHalCreate(void** out) {
    if (!out) return E_POINTER;
    *out = new (std::nothrow) AcpHal;
    return *out ? S_OK : E_OUTOFMEMORY;
}

HRESULT WINAPI ApuAlloc(void** va, uint32_t* apu, uint32_t size, uint32_t alignment);
HRESULT WINAPI ApuFree(void* va);

// AcpHalAllocateShapeContexts(SHAPE_CONTEXTS*) / AcpHalReleaseShapeContexts() (authorized GDK
// documentation; layout and element sizes derived from it, no header text): the caller fills six
// counts, the call allocates each array from the APU heap and returns its CPU pointer and APU
// address. Allocating twice without a release fails with ACP_E_ALREADY_ALLOCATED.
struct ShapeContexts {
    uint32_t counts[6];      // SRC, EQ/Comp, Filt/Vol, DMA, XMA, PCM
    void* arrays[6];         // CPU pointers, same order
    uint32_t apu[6];         // APU addresses, same order
};
static_assert(sizeof(ShapeContexts) == 96, "SHAPE_CONTEXTS is 96 bytes");
static_assert(offsetof(ShapeContexts, arrays) == 24 && offsetof(ShapeContexts, apu) == 72, "SHAPE_CONTEXTS layout");
constexpr uint32_t kShapeElementBytes[6] = {32, 160, 32, 16, 64, 32};
constexpr HRESULT kAcpAlreadyAllocated = static_cast<HRESULT>(0x8AC80001);
constexpr uint32_t kDefaultApuHeapBytes = 64u << 20;

void* shape_arrays[6];
bool shape_allocated = false;

HRESULT WINAPI AcpHalAllocateShapeContexts(void* argument) {
    auto* contexts = static_cast<ShapeContexts*>(argument);
    if (!contexts) return E_INVALIDARG;
    if (shape_allocated) return kAcpAlreadyAllocated;
    for (int i = 0; i < 6; ++i) {
        if (contexts->counts[i] > (0xFFFFFFFFu / kShapeElementBytes[i])) return E_INVALIDARG;
    }
    {
        // The console has a default non-cached APU heap; create one when the title made none.
        std::lock_guard guard(heap_lock);
        if (!heap_created) {
            capacity = kDefaultApuHeapBytes;
            used = 0;
            heap_created = true;
            bx_log_emit(BX_LOG_INFO, "acphal", "apu_default_heap", "no ApuCreateHeap before shape contexts: 64 MB default heap");
        }
    }
    void* arrays[6] = {};
    uint32_t apu[6] = {};
    for (int i = 0; i < 6; ++i) {
        if (!contexts->counts[i]) continue;
        const uint32_t bytes = contexts->counts[i] * kShapeElementBytes[i];
        const HRESULT hr = ApuAlloc(&arrays[i], &apu[i], bytes, 64);
        if (FAILED(hr)) {
            for (int j = 0; j < i; ++j) ApuFree(arrays[j]);
            return E_OUTOFMEMORY;
        }
        std::memset(arrays[i], 0, bytes);
    }
    for (int i = 0; i < 6; ++i) {
        contexts->arrays[i] = arrays[i];
        contexts->apu[i] = apu[i];
        shape_arrays[i] = arrays[i];
    }
    shape_allocated = true;
    char detail[160];
    std::snprintf(detail, sizeof(detail), "src=%u eqcomp=%u filtvol=%u dma=%u xma=%u pcm=%u", contexts->counts[0],
                  contexts->counts[1], contexts->counts[2], contexts->counts[3], contexts->counts[4], contexts->counts[5]);
    bx_log_emit(BX_LOG_INFO, "acphal", "shape_contexts_allocated", detail);
    return S_OK;
}

HRESULT WINAPI AcpHalReleaseShapeContexts(void) {
    if (!shape_allocated) return S_OK;
    for (void*& array : shape_arrays) {
        ApuFree(array);
        array = nullptr;
    }
    shape_allocated = false;
    return S_OK;
}

HRESULT WINAPI ApuCreateHeap(uint32_t cached, uint32_t non_cached) {
    std::lock_guard guard(heap_lock);
    if (allocations) return HRESULT_FROM_WIN32(ERROR_BUSY);
    // A zero-capacity heap must not report S_OK: it can never satisfy an
    // allocation, so creating it is a caller error (#580). ApuAlloc already
    // refused such requests with E_OUTOFMEMORY.
    if (uint64_t(cached) + non_cached == 0) return E_INVALIDARG;
    // Invariant: allocations == nullptr implies used == 0; reset explicitly.
    used = 0;
    capacity = uint64_t(cached) + non_cached;
    heap_created = true;
    return S_OK;
}

HRESULT WINAPI ApuAlloc(void** va, uint32_t* apu, uint32_t size, uint32_t alignment) {
    if (va) *va = nullptr;
    if (apu) *apu = 0;
    if (!va && !apu) return E_POINTER;
    if (alignment && (alignment & (alignment - 1))) return E_INVALIDARG;
    if (alignment < 64) alignment = 64;
    if (!size) size = 64;
    std::lock_guard guard(heap_lock);
    if (!heap_created || size > capacity - used) return E_OUTOFMEMORY;
    uint64_t base = alignment;
    Allocation** link = &allocations;
    while (*link && base + size > (*link)->base) {
        const uint64_t end = uint64_t((*link)->base) + (*link)->size;
        base = (end + alignment - 1) & ~(uint64_t(alignment) - 1);
        link = &(*link)->next;
    }
    if (base + size > (uint64_t{1} << 32)) return E_OUTOFMEMORY;
    void* ptr = _aligned_malloc(size, alignment);
    if (!ptr) return E_OUTOFMEMORY;
    auto* entry = new (std::nothrow) Allocation{reinterpret_cast<uintptr_t>(ptr),
                                                static_cast<uint32_t>(base), size, *link};
    if (!entry) {
        _aligned_free(ptr);
        return E_OUTOFMEMORY;
    }
    *link = entry;
    used += size;
    if (va) *va = ptr;
    if (apu) *apu = entry->base;
    return S_OK;
}

HRESULT WINAPI ApuFree(void* va) {
    if (!va) return S_OK;
    std::lock_guard guard(heap_lock);
    for (auto** link = &allocations; *link; link = &(*link)->next) {
        auto* entry = *link;
        if (entry->va != reinterpret_cast<uintptr_t>(va)) continue;
        *link = entry->next;
        used -= entry->size;
        _aligned_free(va);
        delete entry;
        return S_OK;
    }
    return E_INVALIDARG;
}

static uint32_t lookup_va(const void* va, uint32_t size) {
    const auto address = reinterpret_cast<uintptr_t>(va);
    std::lock_guard guard(heap_lock);
    for (auto* entry = allocations; entry; entry = entry->next) {
        const auto offset = address - entry->va;
        if (offset < entry->size && size <= entry->size - offset)
            return entry->base + static_cast<uint32_t>(offset);
    }
    return 0;
}

BOOL WINAPI ApuIsVirtualAddressValid(const void* va, uint32_t size) {
    return lookup_va(va, size) != 0;
}

void* WINAPI ApuMapApuAddress(uint32_t address) {
    std::lock_guard guard(heap_lock);
    for (auto* entry = allocations; entry && entry->base <= address; entry = entry->next) {
        const auto offset = address - entry->base;
        if (offset < entry->size) return reinterpret_cast<void*>(entry->va + offset);
    }
    return nullptr;
}

uint32_t WINAPI ApuMapVirtualAddress(const void* va) { return lookup_va(va, 1); }
}
