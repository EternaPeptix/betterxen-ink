/*
 * BCPack conformance through XCRDAPI.dll's IDStorageQueueX.
 *
 * The compressed source is the byte-exact stream generated and pinned by
 * bx-bcpack's `builtin_bc1_stream_for_the_conformance_fixture` test. Unlike
 * the older vendored tests, that stream uses Tables::builtin(), not synthetic
 * uniform tables. The expected BC1 block is independently re-derived below
 * from the record's RGB565 residuals and the shipped rank1 values printed by
 * that test (0x00/0x11/0x22/0x33 -> 85/149/51/94), not by calling the decoder.
 */
#include <windows.h>

#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstring>

#include "dstorage.h"

extern "C" __declspec(dllimport) HRESULT WINAPI DStorageGetFactory(REFIID riid, void** ppv);

struct XboxQueueDesc {
    UINT64 source_type;
    UINT16 capacity;
    INT8 priority;
    UINT8 reserved_pad[5];
    PCSTR name;
    UINT64 flags;
};

struct XboxRequest {
    UINT64 options;
    void* destination;
    UINT64 destination_pad;
    UINT32 destination_size;
    UINT32 reserved1c;
    void* source_ptr;
    UINT64 file_offset;
    UINT32 source_size;
    UINT32 reserved34;
};

struct IXboxDStorageStatusArray : IUnknown {
    virtual bool STDMETHODCALLTYPE IsComplete(UINT32 index) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetHResult(UINT32 index) = 0;
};

struct IXboxDStorageQueue : IUnknown {
    virtual void STDMETHODCALLTYPE EnqueueRequest(const XboxRequest* request) = 0;
    virtual void STDMETHODCALLTYPE EnqueueStatus(IXboxDStorageStatusArray* status_array, UINT32 index) = 0;
    virtual void STDMETHODCALLTYPE EnqueueSignal(void* fence, UINT64 value) = 0;
    virtual void STDMETHODCALLTYPE Submit() = 0;
    virtual void STDMETHODCALLTYPE CancelRequestsWithTag(UINT64 mask, UINT64 value) = 0;
    virtual void STDMETHODCALLTYPE Close() = 0;
    virtual HANDLE STDMETHODCALLTYPE GetErrorEvent() = 0;
    virtual void STDMETHODCALLTYPE RetrieveErrorRecord(void* record) = 0;
    virtual void STDMETHODCALLTYPE Query(void* info) = 0;
};

struct IXboxDStorageFactory : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE CreateQueue(const void* desc, REFIID riid, void** ppv) = 0;
    virtual HRESULT STDMETHODCALLTYPE OpenFile(const WCHAR* path, REFIID riid, void** ppv) = 0;
    virtual HRESULT STDMETHODCALLTYPE CreateStatusArray(UINT32 capacity, PCSTR name, REFIID riid, void** ppv) = 0;
    virtual void STDMETHODCALLTYPE SetDebugFlags(UINT32 flags) = 0;
    virtual HRESULT STDMETHODCALLTYPE StubSlot7() = 0;
    virtual HRESULT STDMETHODCALLTYPE SetStagingBufferSize(UINT32 size) = 0;
    virtual HRESULT STDMETHODCALLTYPE StubSlot9() = 0;
    virtual HRESULT STDMETHODCALLTYPE CreateQueueX(const XboxQueueDesc* desc, REFIID riid, void** ppv) = 0;
};

namespace {
constexpr IID kXboxFactoryIid{0x62959d11, 0xd45f, 0x4884, {0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae}};
constexpr IID kXboxStatusArrayIid{0xcd66d752, 0x2786, 0x44f7, {0x90, 0x70, 0xe2, 0xa6, 0xfd, 0xad, 0x3f, 0x1b}};
constexpr IID kXboxQueueIid{0x3c02cb0c, 0xc050, 0x4195, {0x99, 0xa1, 0xa1, 0xce, 0x94, 0xba, 0x33, 0xc5}};

int g_failed = 0;
void gate(bool pass, const char* name, const char* fmt, ...) {
    std::printf("gate %s %s ", name, pass ? "pass" : "FAIL");
    va_list args;
    va_start(args, fmt);
    std::vprintf(fmt, args);
    va_end(args);
    std::printf("\n");
    if (!pass) ++g_failed;
}

bool wait_complete(IXboxDStorageStatusArray* status, UINT32 index) {
    for (int i = 0; i < 500; ++i) {
        if (status->IsComplete(index)) return true;
        Sleep(10);
    }
    return false;
}

// 104-byte BC1 stream from Tables::builtin(), one record, no references.
const uint8_t kBc1Stream[] = {
    0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 3, 3, 3, 3, 3, 3,
    1, 1, 32, 64, 32, 32, 64, 32, 1, 1, 0, 0, 0, 0, 0, 0,
    0, 0, 16, 16, 48, 64, 40, 96, 2, 2, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1,
    1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    4, 4, 4, 4, 1, 1, 1, 1, 1, 0, 0, 0, 0, 17, 34, 51,
    2, 0, 0, 0, 0, 0, 0, 0,
};
static_assert(sizeof(kBc1Stream) == 104, "pinned BC1 stream length");

void expected_bc1(uint8_t out[8]) {
    // Record residuals are zigzag(1..6), with a zero endpoint reference.
    const uint8_t ep[6] = {1, 2, 3, 4, 5, 6};
    const uint16_t c0 = uint16_t(ep[0]) << 11 | uint16_t(ep[1]) << 5 | ep[2];
    const uint16_t c1 = uint16_t(ep[3]) << 11 | uint16_t(ep[4]) << 5 | ep[5];
    const uint8_t rank[4] = {85, 149, 51, 94};
    const uint8_t wire[4] = {0, 2, 3, 1};
    uint32_t bits = 0;
    for (unsigned q = 0; q < 4; ++q) {
        const unsigned base = (q >> 1) * 8 + (q & 1) * 2;
        const unsigned offsets[4] = {0, 1, 4, 5};
        for (unsigned k = 0; k < 4; ++k) {
            const unsigned ix = (rank[q] >> (2 * k)) & 3;
            bits |= uint32_t(wire[ix]) << (2 * (base + offsets[k]));
        }
    }
    std::memcpy(out, &c0, 2);
    std::memcpy(out + 2, &c1, 2);
    std::memcpy(out + 4, &bits, 4);
}

XboxRequest memory_request(const uint8_t* source, uint32_t source_size,
                             uint8_t* destination, uint32_t destination_size, uint32_t bc) {
    XboxRequest request{};
    request.options = 0x400000ull | (uint64_t(bc) << 1);
    request.destination = destination;
    request.destination_size = destination_size;
    request.source_ptr = const_cast<uint8_t*>(source);
    request.source_size = source_size;
    return request;
}
} // namespace

int main() {
    IXboxDStorageFactory* factory = nullptr;
    HRESULT hr = DStorageGetFactory(kXboxFactoryIid, reinterpret_cast<void**>(&factory));
    gate(hr == S_OK && factory, "bcpack.factory", "hr=0x%08lx", static_cast<unsigned long>(hr));
    if (!factory) return 1;

    XboxQueueDesc desc{};
    desc.source_type = 1;
    desc.capacity = 16;
    desc.priority = 0;
    desc.name = "bcpack_memory_queue";
    desc.flags = 1;
    IXboxDStorageQueue* queue = nullptr;
    hr = factory->CreateQueueX(&desc, kXboxQueueIid, reinterpret_cast<void**>(&queue));
    gate(hr == S_OK && queue, "bcpack.queue", "hr=0x%08lx", static_cast<unsigned long>(hr));
    IXboxDStorageStatusArray* status = nullptr;
    hr = factory->CreateStatusArray(4, "bcpack_status", kXboxStatusArrayIid,
                                    reinterpret_cast<void**>(&status));
    gate(hr == S_OK && status, "bcpack.status", "hr=0x%08lx", static_cast<unsigned long>(hr));
    if (!queue || !status) return 1;

    uint8_t expected[8];
    expected_bc1(expected);
    uint8_t decoded[8];
    std::memset(decoded, 0xa5, sizeof(decoded));
    XboxRequest valid = memory_request(kBc1Stream, sizeof(kBc1Stream), decoded, sizeof(decoded), 1);
    queue->EnqueueRequest(&valid);
    queue->EnqueueStatus(status, 0);
    queue->Submit();
    const bool completed = wait_complete(status, 0);
    hr = status->GetHResult(0);
    gate(completed && hr == S_OK, "bcpack.roundtrip", "compressed=%u decompressed=%u hr=0x%08lx",
         static_cast<unsigned>(sizeof(kBc1Stream)), static_cast<unsigned>(sizeof(decoded)),
         static_cast<unsigned long>(hr));
    gate(std::memcmp(decoded, expected, sizeof(expected)) == 0, "bcpack.bytes",
         "expected=%02x%02x%02x%02x%02x%02x%02x%02x got=%02x%02x%02x%02x%02x%02x%02x%02x",
         expected[0], expected[1], expected[2], expected[3], expected[4], expected[5], expected[6], expected[7],
         decoded[0], decoded[1], decoded[2], decoded[3], decoded[4], decoded[5], decoded[6], decoded[7]);

    // Truncation must fail and leave the destination sentinel untouched.
    uint8_t malformed_out[8];
    std::memset(malformed_out, 0x3c, sizeof(malformed_out));
    XboxRequest malformed = memory_request(kBc1Stream, sizeof(kBc1Stream) / 2,
                                           malformed_out, sizeof(malformed_out), 1);
    queue->EnqueueRequest(&malformed);
    queue->EnqueueStatus(status, 1);
    queue->Submit();
    const bool bad_completed = wait_complete(status, 1);
    hr = status->GetHResult(1);
    gate(bad_completed && hr == E_FAIL, "bcpack.malformed", "compressed=%u hr=0x%08lx",
         static_cast<unsigned>(sizeof(kBc1Stream) / 2), static_cast<unsigned long>(hr));
    uint8_t sentinel[8];
    std::memset(sentinel, 0x3c, sizeof(sentinel));
    gate(std::memcmp(malformed_out, sentinel, sizeof(sentinel)) == 0,
         "bcpack.malformed_unchanged", "bytes=%u", static_cast<unsigned>(sizeof(malformed_out)));

    // BC2 is deliberately unsupported: an honest E_NOTIMPL, not a copy.
    uint8_t unsupported_out[16];
    std::memset(unsupported_out, 0x5a, sizeof(unsupported_out));
    XboxRequest unsupported = memory_request(kBc1Stream, sizeof(kBc1Stream),
                                             unsupported_out, sizeof(unsupported_out), 2);
    queue->EnqueueRequest(&unsupported);
    queue->EnqueueStatus(status, 2);
    queue->Submit();
    const bool unsupported_completed = wait_complete(status, 2);
    hr = status->GetHResult(2);
    gate(unsupported_completed && hr == E_NOTIMPL, "bcpack.unsupported", "bc=2 hr=0x%08lx",
         static_cast<unsigned long>(hr));
    uint8_t untouched[16];
    std::memset(untouched, 0x5a, sizeof(untouched));
    gate(std::memcmp(unsupported_out, untouched, sizeof(untouched)) == 0,
         "bcpack.unsupported_unchanged", "bytes=%u",
         static_cast<unsigned>(sizeof(unsupported_out)));

    queue->Close();
    queue->Release();
    status->Release();
    factory->Release();
    std::printf("%s test_xcrdapi_bcpack compressed=%u decompressed=%u failures=%d\n",
                g_failed ? "FAIL" : "PASS", static_cast<unsigned>(sizeof(kBc1Stream)),
                static_cast<unsigned>(sizeof(decoded)), g_failed);
    return g_failed ? 1 : 0;
}
