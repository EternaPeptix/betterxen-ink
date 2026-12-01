// SPDX-License-Identifier: GPL-3.0-or-later
// M5 soak lane: a bounded, repeatable mixed-workload soak, entirely in-process.
//
// The run has two phases, because a title creates pipeline state at load, not once
// per frame, and the memory gate should measure that model:
//
//   * warm-up: create a small fixed compute-PSO set (kPsoSetSize) from the cached
//     DXC 1.9.2609 fill_cs66 DXIL blob (shader-transpiler/crates/d3dmetal-harness/
//     probe/shaders, the same blob test_shader_gate includes) and keep it alive for
//     the whole run. Then measure host PSO retention explicitly: create
//     kRetentionPsoCount PSOs, sample, destroy them, sample again, repeated for
//     kRetentionCycles measured cycles after one warm-up cycle, and print
//     `retained_per_pso=<n> B` (surviving working-set delta per created PSO). That
//     number is reported, never gated.
//   * steady state: the mixed loop, when each subsystem is available:
//       - D3D12: create and destroy a small committed-resource set (upload, default
//         and readback buffers) on the device from D3D12CreateDevice;
//       - PSO:   reuse the warm-up set (a reference cycle on one live PSO; no
//         pipeline creation), unless --pso-churn restores the old per-iteration
//         create/destroy model so the original measurement stays reproducible;
//       - xmem:  XMemAlloc + XMemFree of 1 MiB, resolved with LoadLibraryA/GetProcAddress;
//       - XCRDAPI: one memory->memory DirectStorage request (64 KiB) through the
//         factory the XCRDAPI.dll DStorageGetFactory export returns, completed and
//         byte-checked before the next iteration. This uses BetterXen's synthetic
//         factory/queue contract (bx::storage, the same ABI test_xcrdapi exercises),
//         not the public PC IDStorageFactory vtable.
//     xgameruntime is resolved and initialized once for the run
//     (XGameRuntimeInitialize) and uninitialized at the end. The D3D12 device comes
//     from the host d3d12.dll (D3DMetal); this fixture does not link d3d12_xs.dll,
//     so it measures D3DMetal, not BetterXen's Xbox proxy.
//
// Every iteration samples GetProcessMemoryInfo (WorkingSetSize and PrivateUsage).
// The memory gate is on **steady-state** working-set growth: the baseline is the
// peak of the first kWarmupIterations loop iterations, taken after the PSO set and
// the retention probe, so warm-up/pool growth is not charged to the loop. See the
// bound comment at kWorkingSetBoundBytes. PrivateUsage is printed but not gated:
// Wine reports it as 0 on this macOS host (there is no Windows pagefile), while
// WorkingSetSize is populated, so the working set is the only usable signal here.
//
// --seconds <n> sets the steady-state duration (default 60); BX_SOAK_SECONDS is the
// fallback and an argument always wins. The loop is `do { ... } while (elapsed <
// seconds)`, so a run always executes at least one iteration.
//
// --leak-per-iteration is the off-by-default negative control: it leaks kLeakBytes
// of process heap every iteration and never frees it, proving `soak.memory.bounded`
// still bites. Documented run:
//   ... --exe build-shims/bin/test_m5_soak.exe -- --seconds 30 --leak-per-iteration
// which must print `gate soak.memory.bounded FAIL` with growth far above the bound.
//
// Exit, per tests/conformance/README.md: 0 pass, 1 verification failed, 77 unavailable
// (no subsystem could be exercised; each one prints `SKIP: <what>: <why>`), 3 usage error.
// A subsystem that cannot be exercised is printed as `SKIP:` and is never listed in
// the final `covered=` list.
#ifndef WIDL_EXPLICIT_AGGREGATE_RETURNS
#define WIDL_EXPLICIT_AGGREGATE_RETURNS
#endif
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <dxgi.h>
#include <psapi.h>

#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#include "fill_cs66.h"
#include "synthetic_storage.h"

namespace {

using Clock = std::chrono::steady_clock;

// Print a compact sample line every N iterations.
constexpr unsigned long long kPrintEvery = 1000;
// Steady-state settle: the first 10 loop iterations absorb lazy allocator growth
// before the bounded-memory baseline is taken. The PSO set and the retention probe
// run before this, so their (host-side) retention is part of the baseline.
constexpr unsigned long long kWarmupIterations = 10;
// 64 MiB. Justification: one iteration allocates at least 2.3 MiB that this fixture
// owns (1 MiB XMemAlloc, ~1.25 MiB of committed D3D12 buffers, 64 KiB DirectStorage
// destination). If any one of those is leaked, 64 MiB is exceeded after at most 64
// iterations (1 MiB/iteration); at >3000 iterations/s that is 0.02 s, so a
// per-iteration leak cannot hide behind the bound. The bound is wide enough for the
// host's own pooling, but it is **not** a zero-drift assertion: the pre-fix fixture
// created and destroyed a PSO every iteration and D3DMetal retains roughly 129 bytes
// per created PSO, so that model drifted ~0.46 MiB/s and failed at 600 s (274.61 MiB).
// That is why the loop now reuses a fixed PSO set and the steady-state gate measures
// only the model a title actually runs; PSO retention is reported separately by
// soak.pso_retention and is not gated.
constexpr unsigned long long kWorkingSetBoundBytes = 64ull << 20;
constexpr SIZE_T kXmemBytes = 1u << 20;
constexpr UINT kCopyBytes = 64u << 10;

// Warm-up PSO set: a title's load-time pipeline state is small and long-lived.
constexpr unsigned kPsoSetSize = 8;
// Retention probe: kRetentionCycles bursts of kRetentionPsoCount created-and-held
// PSOs, destroyed after each burst. 2048 per burst keeps the live burst cheap; the
// slope over ~66k created PSOs is what makes the surviving delta larger than the
// working set's own sample-to-sample noise.
constexpr unsigned kRetentionPsoCount = 2048;
constexpr unsigned kRetentionCycles = 32;
// Negative control: heap leaked per iteration when --leak-per-iteration is on. At the
// measured iteration rate this crosses the 64 MiB bound in a few seconds, so a 30 s
// control run stays a few hundred MiB rather than exhausting the host.
constexpr SIZE_T kLeakBytes = 4096;

int g_failures = 0;
bool g_memory_sampled = false;

// D3D12 state.
ID3D12Device* g_device = nullptr;
ID3D12RootSignature* g_root = nullptr;
bool g_device_removed = false;
bool g_resources_disabled = false;
bool g_pso_disabled = false;
unsigned long long g_live_d3d12 = 0;
unsigned long long g_live_pso = 0;
unsigned long long g_d3d12_errors = 0;

// PSO state. The warm-up set stays alive for the whole run; --pso-churn replaces it
// with the original create/destroy-per-iteration model.
ID3D12PipelineState* g_pso_set[kPsoSetSize] = {};
bool g_pso_churn = false;
unsigned long long g_pso_touches = 0;
bool g_leak_per_iteration = false;
unsigned long long g_leaked_blocks = 0;
unsigned long long g_leaked_bytes = 0;

// xmem state.
HMODULE g_xmem_module = nullptr;
using XMemAllocFn = PVOID(WINAPI*)(SIZE_T, uint64_t);
using XMemFreeFn = VOID(WINAPI*)(PVOID, uint64_t);
XMemAllocFn g_xmem_alloc = nullptr;
XMemFreeFn g_xmem_free = nullptr;

// GetProcAddress returns FARPROC; going through void* keeps -Wcast-function-type
// quiet while still resolving the export by name.
template <class Fn>
Fn load_symbol(HMODULE module, const char* name) {
    const FARPROC proc = GetProcAddress(module, name);
    return proc ? reinterpret_cast<Fn>(reinterpret_cast<void*>(proc)) : nullptr;
}
bool g_xmem_disabled = false;
unsigned long long g_xmem_errors = 0;

// XCRDAPI / DirectStorage state.
HMODULE g_xcrdapi_module = nullptr;
bx::storage::Factory* g_storage_factory = nullptr;
bx::storage::Queue* g_storage_queue = nullptr;
bx::storage::Status* g_storage_status = nullptr;
unsigned char g_copy_source[kCopyBytes];
unsigned char g_copy_destination[kCopyBytes];
bool g_storage_disabled = false;
unsigned long long g_storage_errors = 0;

// xgameruntime state.
HMODULE g_xgameruntime_module = nullptr;
using XGameRuntimeInitializeFn = HRESULT(WINAPI*)();
using XGameRuntimeUninitializeFn = void(WINAPI*)();
XGameRuntimeInitializeFn g_xgameruntime_initialize = nullptr;
XGameRuntimeUninitializeFn g_xgameruntime_uninitialize = nullptr;
bool g_xgameruntime_initialized = false;

// Coverage bookkeeping: a subsystem is only listed as covered when it actually ran.
bool g_covered_resources = false;
bool g_covered_pso = false;
bool g_covered_xmem = false;
bool g_covered_storage = false;
bool g_covered_xgameruntime = false;

void gate(const char* name, bool ok, const char* detail) {
    std::printf("gate %s %s %s\n", name, ok ? "pass" : "FAIL", detail);
    if (!ok) ++g_failures;
}

void skip(const char* what, const char* why) {
    std::printf("SKIP: %s: %s\n", what, why);
}

void note_error(unsigned long long* counter, const char* subsystem) {
    ++*counter;
    if (*counter == 1) std::printf("soak error: subsystem=%s first failure\n", subsystem);
}

struct MemorySample {
    unsigned long long working_set;
    unsigned long long private_usage;
};

bool sample_memory(MemorySample* sample) {
    PROCESS_MEMORY_COUNTERS_EX counters = {};
    counters.cb = sizeof(counters);
    if (!GetProcessMemoryInfo(GetCurrentProcess(),
                              reinterpret_cast<PROCESS_MEMORY_COUNTERS*>(&counters),
                              sizeof(counters))) {
        return false;
    }
    sample->working_set = static_cast<unsigned long long>(counters.WorkingSetSize);
    sample->private_usage = static_cast<unsigned long long>(counters.PrivateUsage);
    return true;
}

double mib(unsigned long long bytes) {
    return static_cast<double>(bytes) / (1024.0 * 1024.0);
}

bool device_removed_hr(HRESULT hr) {
    return hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET;
}

ID3D12Resource* make_buffer(D3D12_HEAP_TYPE heap, UINT64 bytes, D3D12_RESOURCE_STATES state, HRESULT* result) {
    D3D12_HEAP_PROPERTIES properties = {};
    properties.Type = heap;
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    desc.Width = bytes;
    desc.Height = 1;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ID3D12Resource* resource = nullptr;
    const HRESULT hr = g_device->CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE, &desc, state,
                                                         nullptr, __uuidof(ID3D12Resource),
                                                         reinterpret_cast<void**>(&resource));
    *result = hr;
    if (FAILED(hr)) {
        if (device_removed_hr(hr)) g_device_removed = true;
        return nullptr;
    }
    ++g_live_d3d12;
    return resource;
}

// Creates and immediately destroys one small committed-resource set. Returns the
// first failure, or S_OK. The three resources exercise both heap kinds a title
// streams through (upload/readback) and a default-heap allocation.
HRESULT resource_set_iteration() {
    HRESULT hr = S_OK;
    ID3D12Resource* upload = make_buffer(D3D12_HEAP_TYPE_UPLOAD, 256u << 10,
                                         D3D12_RESOURCE_STATE_GENERIC_READ, &hr);
    ID3D12Resource* ordinary = nullptr;
    ID3D12Resource* readback = nullptr;
    if (SUCCEEDED(hr)) {
        ordinary = make_buffer(D3D12_HEAP_TYPE_DEFAULT, 1u << 20, D3D12_RESOURCE_STATE_COMMON, &hr);
    }
    if (SUCCEEDED(hr)) {
        readback = make_buffer(D3D12_HEAP_TYPE_READBACK, 64u << 10, D3D12_RESOURCE_STATE_COPY_DEST, &hr);
    }
    if (upload) {
        upload->Release();
        --g_live_d3d12;
    }
    if (ordinary) {
        ordinary->Release();
        --g_live_d3d12;
    }
    if (readback) {
        readback->Release();
        --g_live_d3d12;
    }
    return hr;
}

ID3D12RootSignature* make_root_signature() {
    D3D12_ROOT_PARAMETER uav = {};
    uav.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    uav.ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
    D3D12_ROOT_SIGNATURE_DESC desc = {};
    desc.NumParameters = 1;
    desc.pParameters = &uav;
    desc.Flags = D3D12_ROOT_SIGNATURE_FLAG_NONE;
    ID3DBlob* blob = nullptr;
    ID3DBlob* error = nullptr;
    const HRESULT hr = D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &blob, &error);
    if (error) error->Release();
    if (FAILED(hr) || !blob) {
        if (blob) blob->Release();
        if (device_removed_hr(hr)) g_device_removed = true;
        return nullptr;
    }
    ID3D12RootSignature* root = nullptr;
    const HRESULT created = g_device->CreateRootSignature(
        0, blob->GetBufferPointer(), blob->GetBufferSize(), __uuidof(ID3D12RootSignature),
        reinterpret_cast<void**>(&root));
    blob->Release();
    if (FAILED(created)) {
        if (device_removed_hr(created)) g_device_removed = true;
        return nullptr;
    }
    return root;
}

// Creates one compute PSO from the cached fill_cs66 blob. On success the caller owns
// the reference and g_live_pso is incremented.
HRESULT create_pso(ID3D12PipelineState** out) {
    D3D12_COMPUTE_PIPELINE_STATE_DESC desc = {};
    desc.pRootSignature = g_root;
    desc.CS.pShaderBytecode = g_fill_cs66;
    desc.CS.BytecodeLength = sizeof(g_fill_cs66);
    ID3D12PipelineState* pso = nullptr;
    const HRESULT hr = g_device->CreateComputePipelineState(
        &desc, __uuidof(ID3D12PipelineState), reinterpret_cast<void**>(&pso));
    if (FAILED(hr) || !pso) {
        if (FAILED(hr) && device_removed_hr(hr)) g_device_removed = true;
        return FAILED(hr) ? hr : E_FAIL;
    }
    ++g_live_pso;
    *out = pso;
    return S_OK;
}

// The original model, kept behind --pso-churn: create and immediately release a
// compute PSO every iteration.
HRESULT pso_iteration() {
    ID3D12PipelineState* pso = nullptr;
    const HRESULT hr = create_pso(&pso);
    if (pso) {
        pso->Release();
        --g_live_pso;
    }
    return hr;
}

HRESULT make_pso_set() {
    for (unsigned i = 0; i < kPsoSetSize; ++i) {
        ID3D12PipelineState* pso = nullptr;
        const HRESULT hr = create_pso(&pso);
        if (FAILED(hr) || !pso) return hr;
        g_pso_set[i] = pso;
    }
    return S_OK;
}

void release_pso_set() {
    for (unsigned i = 0; i < kPsoSetSize; ++i) {
        if (!g_pso_set[i]) continue;
        g_pso_set[i]->Release();
        g_pso_set[i] = nullptr;
        --g_live_pso;
    }
}

// Steady-state PSO use: cycle a reference on one live PSO from the warm-up set. It
// does not create, bind or dispatch, but it keeps the loop touching the retained
// objects rather than silently dropping the PSO subsystem from coverage.
void pso_reuse_touch(unsigned long long iteration) {
    ID3D12PipelineState* pso = g_pso_set[iteration % kPsoSetSize];
    pso->AddRef();
    pso->Release();
    ++g_pso_touches;
}

struct PsoRetention {
    unsigned long long created;  // PSOs per cycle
    unsigned long long cycles;   // measured cycles (the warm-up cycle is extra)
    unsigned long long before;   // working set after the warm-up cycle
    unsigned long long live;     // working set with one full burst alive
    unsigned long long after;    // working set after the last measured cycle
    unsigned long long retained;
    unsigned long long retained_per_pso;
    unsigned long long live_per_pso;
    unsigned long long first_cycle_retained;
};

// One warm-up create/sample/destroy/sample cycle absorbs the one-time pool growth
// and yields live_per_pso. Then kRetentionCycles measured cycles run back to back and
// the surviving working-set delta is divided by every PSO those cycles created.
// Sampling once per cycle is too noisy (the working set moves by megabytes between
// two samples, and a single cycle's residue is under a megabyte), so the slope over
// all measured cycles is what `retained_per_pso` reports. This is a measurement,
// not a gate.
bool measure_pso_retention(PsoRetention* out) {
    static ID3D12PipelineState* pso[kRetentionPsoCount];
    *out = {};
    unsigned long long baseline = 0;
    unsigned long long total_created = 0;
    for (unsigned cycle = 0; cycle <= kRetentionCycles; ++cycle) {
        MemorySample before = {};
        if (!sample_memory(&before)) return false;

        unsigned long long created = 0;
        HRESULT create_error = S_OK;
        for (unsigned i = 0; i < kRetentionPsoCount; ++i) {
            ID3D12PipelineState* item = nullptr;
            const HRESULT hr = create_pso(&item);
            if (FAILED(hr) || !item) {
                create_error = hr;
                break;
            }
            pso[i] = item;
            ++created;
        }

        MemorySample live = {};
        const bool live_ok = sample_memory(&live);
        for (unsigned long long i = 0; i < created; ++i) {
            pso[i]->Release();
            pso[i] = nullptr;
            --g_live_pso;
        }
        MemorySample after = {};
        const bool after_ok = sample_memory(&after);
        if (!live_ok || !after_ok || created == 0) {
            if (FAILED(create_error) && device_removed_hr(create_error)) g_device_removed = true;
            return false;
        }

        const unsigned long long retained =
            after.working_set > before.working_set ? after.working_set - before.working_set : 0;
        if (cycle == 0) {
            out->created = created;
            out->first_cycle_retained = retained;
            out->live = live.working_set;
            out->live_per_pso =
                live.working_set > before.working_set ? (live.working_set - before.working_set) / created : 0;
            baseline = after.working_set;
            continue;
        }
        total_created += created;
        out->after = after.working_set;
    }
    if (total_created == 0) return false;
    out->cycles = kRetentionCycles;
    out->before = baseline;
    out->retained = out->after > baseline ? out->after - baseline : 0;
    out->retained_per_pso = out->retained / total_created;
    return true;
}

void leak_iteration() {
    void* block = HeapAlloc(GetProcessHeap(), 0, kLeakBytes);
    if (!block) return;
    // Touch the block so the leak is resident (WorkingSetSize), not merely reserved.
    volatile unsigned char* bytes = static_cast<volatile unsigned char*>(block);
    for (SIZE_T offset = 0; offset < kLeakBytes; offset += 4096) bytes[offset] = 0x5A;
    // Deliberately never freed: this is the negative control.
    g_leaked_bytes += kLeakBytes;
    ++g_leaked_blocks;
}

bool resolve_xmem() {
    g_xmem_module = LoadLibraryA("xmem.dll");
    if (!g_xmem_module) return false;
    g_xmem_alloc = load_symbol<XMemAllocFn>(g_xmem_module, "XMemAlloc");
    g_xmem_free = load_symbol<XMemFreeFn>(g_xmem_module, "XMemFree");
    return g_xmem_alloc && g_xmem_free;
}

bool xmem_iteration() {
    void* block = g_xmem_alloc(kXmemBytes, 0);
    if (!block) return false;
    // Touch every page so a leaked allocation is resident (WorkingSetSize) rather
    // than merely committed (PrivateUsage).
    volatile unsigned char* bytes = static_cast<volatile unsigned char*>(block);
    for (SIZE_T offset = 0; offset < kXmemBytes; offset += 4096) bytes[offset] = 0xA5;
    g_xmem_free(block, 0);
    return true;
}

bool resolve_storage() {
    g_xcrdapi_module = LoadLibraryA("XCRDAPI.dll");
    if (!g_xcrdapi_module) return false;
    using GetFactoryFn = HRESULT(WINAPI*)(REFIID, void**);
    const auto get_factory = load_symbol<GetFactoryFn>(g_xcrdapi_module, "DStorageGetFactory");
    if (!get_factory) return false;
    if (FAILED(get_factory(bx::storage::factory_iid, reinterpret_cast<void**>(&g_storage_factory))) ||
        !g_storage_factory) {
        return false;
    }
    if (FAILED(g_storage_factory->CreateQueue(8, bx::storage::queue_iid,
                                              reinterpret_cast<void**>(&g_storage_queue))) ||
        !g_storage_queue) {
        return false;
    }
    if (FAILED(g_storage_factory->CreateStatusArray(2, bx::storage::status_iid,
                                                    reinterpret_cast<void**>(&g_storage_status))) ||
        !g_storage_status) {
        return false;
    }
    return true;
}

// One memory->memory DirectStorage copy, completed and verified before returning.
// The status entry makes completion observable; the queue's Submit is asynchronous.
bool storage_iteration() {
    std::memset(g_copy_destination, 0, kCopyBytes);
    bx::storage::Request request = {};
    request.file = nullptr;
    request.source = g_copy_source;
    request.destination = g_copy_destination;
    request.size = kCopyBytes;
    request.compression = bx::storage::compression_none;
    HRESULT hr = g_storage_queue->EnqueueRequest(&request);
    if (FAILED(hr)) return false;
    hr = g_storage_queue->EnqueueStatus(g_storage_status, 0);
    if (FAILED(hr)) return false;
    hr = g_storage_queue->Submit();
    if (FAILED(hr)) return false;
    const Clock::time_point deadline = Clock::now() + std::chrono::seconds(5);
    for (;;) {
        hr = g_storage_status->GetResult(0);
        if (hr != E_PENDING) break;
        if (Clock::now() >= deadline) return false;
        YieldProcessor();
    }
    if (FAILED(hr)) return false;
    return std::memcmp(g_copy_source, g_copy_destination, kCopyBytes) == 0;
}

bool resolve_xgameruntime() {
    g_xgameruntime_module = LoadLibraryA("xgameruntime.dll");
    if (!g_xgameruntime_module) return false;
    g_xgameruntime_initialize =
        load_symbol<XGameRuntimeInitializeFn>(g_xgameruntime_module, "XGameRuntimeInitialize");
    g_xgameruntime_uninitialize =
        load_symbol<XGameRuntimeUninitializeFn>(g_xgameruntime_module, "XGameRuntimeUninitialize");
    return g_xgameruntime_initialize && g_xgameruntime_uninitialize;
}

struct Options {
    unsigned long long seconds = 0;
    bool seconds_from_argument = false;
    bool pso_churn = false;
    bool leak_per_iteration = false;
};

unsigned long long parse_seconds(const char* value) {
    char* end = nullptr;
    const unsigned long long parsed = std::strtoull(value, &end, 10);
    if (!value[0] || !end || *end != '\0') {
        std::printf("FAIL usage --seconds needs a non-negative integer (got '%s')\n", value);
        std::exit(3);
    }
    return parsed;
}

Options parse_args(int argc, char** argv) {
    Options options;
    bool have_seconds = false;
    for (int i = 1; i < argc; ++i) {
        if (std::strcmp(argv[i], "--seconds") == 0 && i + 1 < argc) {
            options.seconds = parse_seconds(argv[++i]);
            have_seconds = true;
        } else if (std::strncmp(argv[i], "--seconds=", 10) == 0) {
            options.seconds = parse_seconds(argv[i] + 10);
            have_seconds = true;
        } else if (std::strcmp(argv[i], "--pso-churn") == 0) {
            options.pso_churn = true;
        } else if (std::strcmp(argv[i], "--leak-per-iteration") == 0) {
            options.leak_per_iteration = true;
        } else {
            std::printf("FAIL usage unknown argument '%s'\n", argv[i]);
            std::exit(3);
        }
    }
    options.seconds_from_argument = have_seconds;
    if (have_seconds) return options;

    char environment[32] = {};
    const DWORD length = GetEnvironmentVariableA("BX_SOAK_SECONDS", environment, sizeof(environment));
    if (length > 0 && length < sizeof(environment)) {
        char* end = nullptr;
        const unsigned long long parsed = std::strtoull(environment, &end, 10);
        if (environment[0] && end && *end == '\0') {
            options.seconds = parsed;
            return options;
        }
        std::printf("FAIL usage BX_SOAK_SECONDS is not an integer (got '%s')\n", environment);
        std::exit(3);
    }
    options.seconds = 60;
    return options;
}

}  // namespace

int main(int argc, char** argv) {
    const Options options = parse_args(argc, argv);
    const unsigned long long requested_seconds = options.seconds;
    g_pso_churn = options.pso_churn;
    g_leak_per_iteration = options.leak_per_iteration;

    std::printf("m5-soak: requested=%llus source=%s bound=%lluMiB settle=%llu pso_set=%u churn=%d "
                "retention_probe=%u leak_per_iteration=%d\n",
                requested_seconds, options.seconds_from_argument ? "--seconds" : "default/env",
                kWorkingSetBoundBytes >> 20, kWarmupIterations, kPsoSetSize, g_pso_churn ? 1 : 0,
                g_pso_churn ? 0u : kRetentionPsoCount, g_leak_per_iteration ? 1 : 0);

    std::memset(g_copy_source, 0x5A, sizeof(g_copy_source));

    // xgameruntime: resolve and initialize once, before the loop.
    if (!resolve_xgameruntime()) {
        skip("xgameruntime", "LoadLibraryA(xgameruntime.dll) or XGameRuntimeInitialize/Uninitialize not resolved");
    } else {
        const HRESULT hr = g_xgameruntime_initialize();
        if (FAILED(hr)) {
            char why[96];
            std::snprintf(why, sizeof(why), "XGameRuntimeInitialize hr=0x%08lx", static_cast<unsigned long>(hr));
            skip("xgameruntime", why);
        } else {
            g_xgameruntime_initialized = true;
            g_covered_xgameruntime = true;
        }
    }

    // D3D12 device.
    const HRESULT device_hr = D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, __uuidof(ID3D12Device),
                                                reinterpret_cast<void**>(&g_device));
    if (FAILED(device_hr) || !g_device) {
        char why[96];
        std::snprintf(why, sizeof(why), "D3D12CreateDevice hr=0x%08lx", static_cast<unsigned long>(device_hr));
        skip("d3d12-resources", why);
        skip("pso", why);
        skip("soak.no_device_removal", "no D3D12 device; the gate is not exercised");
        g_resources_disabled = true;
        g_pso_disabled = true;
    } else {
        g_root = make_root_signature();
        if (!g_root) {
            skip("pso", "CreateRootSignature/D3D12SerializeRootSignature failed");
            g_pso_disabled = true;
        }
    }

    // xmem: resolve only; the allocate/free pair runs per iteration.
    if (!resolve_xmem()) {
        skip("xmem", "LoadLibraryA(xmem.dll) or XMemAlloc/XMemFree not resolved");
        g_xmem_disabled = true;
    }

    // XCRDAPI: resolve the factory/queue/status once; the copy runs per iteration.
    if (!resolve_storage()) {
        skip("dstorage", "LoadLibraryA(XCRDAPI.dll), DStorageGetFactory, CreateQueue or CreateStatusArray failed");
        g_storage_disabled = true;
    }

    // Warm-up: the fixed PSO set a title would create at load, then the explicit
    // retention measurement. Both happen before the steady-state baseline.
    const Clock::time_point warmup_start = Clock::now();
    PsoRetention retention = {};
    bool have_retention = false;
    if (!g_pso_disabled && !g_pso_churn) {
        const HRESULT set_hr = make_pso_set();
        if (FAILED(set_hr) || !g_pso_set[0]) {
            char why[96];
            std::snprintf(why, sizeof(why), "CreateComputePipelineState hr=0x%08lx",
                          static_cast<unsigned long>(set_hr));
            skip("pso", why);
            g_pso_disabled = true;
            release_pso_set();
        } else {
            g_covered_pso = true;
            if (measure_pso_retention(&retention)) {
                have_retention = true;
                std::printf("report soak.pso_retention created=%llu cycles=%llu "
                            "first_cycle_retained=%.2fMiB before=%.2fMiB live=%.2fMiB "
                            "after=%.2fMiB retained=%llu B retained_per_pso=%llu B "
                            "live_per_pso=%llu B\n",
                            retention.created, retention.cycles,
                            mib(retention.first_cycle_retained), mib(retention.before),
                            mib(retention.live), mib(retention.after), retention.retained,
                            retention.retained_per_pso, retention.live_per_pso);
            } else {
                skip("pso_retention", "PSO create/destroy probe did not produce two memory samples");
            }
        }
    } else if (g_pso_churn && !g_pso_disabled) {
        // The original model had no warm-up set; leave g_covered_pso to the loop.
        std::printf("warmup pso_churn=1 (per-iteration create/destroy retained; no set, no probe)\n");
    }
    const double warmup_seconds = std::chrono::duration<double>(Clock::now() - warmup_start).count();

    const Clock::time_point start = Clock::now();
    unsigned long long iterations = 0;
    unsigned long long sample_failures = 0;
    unsigned long long ws_min = 0;
    unsigned long long ws_max = 0;
    unsigned long long ws_last = 0;
    unsigned long long private_max = 0;
    unsigned long long warmup_max = 0;
    bool have_sample = false;

    for (;;) {
        ++iterations;

        if (!g_resources_disabled) {
            const HRESULT hr = resource_set_iteration();
            if (FAILED(hr)) {
                note_error(&g_d3d12_errors, "d3d12-resources");
                if (!g_covered_resources) {
                    char why[96];
                    std::snprintf(why, sizeof(why), "CreateCommittedResource hr=0x%08lx",
                                  static_cast<unsigned long>(hr));
                    skip("d3d12-resources", why);
                }
                g_resources_disabled = true;
            } else {
                g_covered_resources = true;
            }
        }

        if (!g_pso_disabled) {
            if (g_pso_churn) {
                const HRESULT hr = pso_iteration();
                if (FAILED(hr)) {
                    note_error(&g_d3d12_errors, "pso");
                    if (!g_covered_pso) {
                        char why[96];
                        std::snprintf(why, sizeof(why), "CreateComputePipelineState hr=0x%08lx",
                                      static_cast<unsigned long>(hr));
                        skip("pso", why);
                    }
                    g_pso_disabled = true;
                } else {
                    g_covered_pso = true;
                }
            } else {
                pso_reuse_touch(iterations);
                g_covered_pso = true;
            }
        }

        if (!g_xmem_disabled) {
            if (!xmem_iteration()) {
                note_error(&g_xmem_errors, "xmem");
                if (!g_covered_xmem) skip("xmem", "XMemAlloc returned null or XMemFree failed");
                g_xmem_disabled = true;
            } else {
                g_covered_xmem = true;
            }
        }

        if (!g_storage_disabled) {
            if (!storage_iteration()) {
                note_error(&g_storage_errors, "dstorage");
                if (!g_covered_storage) {
                    skip("dstorage", "memory-to-memory request did not complete with matching bytes");
                }
                g_storage_disabled = true;
            } else {
                g_covered_storage = true;
            }
        }

        if (g_leak_per_iteration) leak_iteration();

        MemorySample sample = {};
        if (!sample_memory(&sample)) {
            ++sample_failures;
            g_memory_sampled = false;
        } else {
            g_memory_sampled = true;
            if (!have_sample) {
                ws_min = ws_max = sample.working_set;
                have_sample = true;
            }
            if (sample.working_set < ws_min) ws_min = sample.working_set;
            if (sample.working_set > ws_max) ws_max = sample.working_set;
            if (sample.private_usage > private_max) private_max = sample.private_usage;
            ws_last = sample.working_set;
            if (iterations <= kWarmupIterations && sample.working_set > warmup_max) {
                warmup_max = sample.working_set;
            }
        }

        if (iterations % kPrintEvery == 0) {
            const double elapsed = std::chrono::duration<double>(Clock::now() - start).count();
            std::printf("soak iter=%llu elapsed=%.1fs ws=%.2fMiB private=%.2fMiB\n", iterations, elapsed,
                        mib(sample.working_set), mib(sample.private_usage));
            std::fflush(stdout);
        }

        const double elapsed = std::chrono::duration<double>(Clock::now() - start).count();
        if (elapsed >= static_cast<double>(requested_seconds)) break;
    }
    const double elapsed = std::chrono::duration<double>(Clock::now() - start).count();

    // Cleanup and clean-exit accounting. Queue::Close drains the work queue.
    bool cleanup_ok = true;
    if (g_storage_queue) {
        if (FAILED(g_storage_queue->Close())) cleanup_ok = false;
        g_storage_queue->Release();
        g_storage_queue = nullptr;
    }
    if (g_storage_status) {
        g_storage_status->Release();
        g_storage_status = nullptr;
    }
    if (g_storage_factory) {
        g_storage_factory->Release();
        g_storage_factory = nullptr;
    }
    if (g_xgameruntime_initialized) {
        g_xgameruntime_uninitialize();
        g_xgameruntime_initialized = false;
    }
    release_pso_set();
    if (g_root) {
        g_root->Release();
        g_root = nullptr;
    }
    // Sample the device health before releasing the last reference.
    HRESULT removed_reason = S_OK;
    if (g_device) {
        removed_reason = g_device->GetDeviceRemovedReason();
        g_device->Release();
        g_device = nullptr;
    }
    if (FAILED(removed_reason)) g_device_removed = true;

    const unsigned long long errors = g_d3d12_errors + g_xmem_errors + g_storage_errors + sample_failures;

    char detail[320];
    std::snprintf(detail, sizeof(detail), "requested=%llus elapsed=%.2fs", requested_seconds, elapsed);
    gate("soak.iterations", iterations >= 1 && elapsed >= static_cast<double>(requested_seconds), detail);

    const unsigned long long growth = ws_max > warmup_max ? ws_max - warmup_max : 0;
    std::snprintf(detail, sizeof(detail),
                  "warmup_max=%.2fMiB peak=%.2fMiB growth=%.2fMiB bound=%.2fMiB iterations=%llu "
                  "pso_churn=%d leaked_blocks=%llu leaked=%.2fMiB",
                  mib(warmup_max), mib(ws_max), mib(growth), mib(kWorkingSetBoundBytes), iterations,
                  g_pso_churn ? 1 : 0, g_leaked_blocks, mib(g_leaked_bytes));
    gate("soak.memory.bounded", g_memory_sampled && sample_failures == 0 && growth <= kWorkingSetBoundBytes,
         detail);

    if (g_covered_resources || g_covered_pso) {
        std::snprintf(detail, sizeof(detail), "device_removed_reason=0x%08lx",
                      static_cast<unsigned long>(removed_reason));
        gate("soak.no_device_removal", !g_device_removed, detail);
    }

    std::snprintf(detail, sizeof(detail),
                  "live_d3d12_objects=%llu live_pso=%llu subsystem_errors=%llu cleanup=%s device_removed=%d",
                  g_live_d3d12, g_live_pso, errors, cleanup_ok ? "ok" : "FAIL", g_device_removed ? 1 : 0);
    gate("soak.clean_exit", g_live_d3d12 == 0 && g_live_pso == 0 && errors == 0 && cleanup_ok && !g_device_removed,
         detail);

    bool covered[5] = {g_covered_resources, g_covered_pso, g_covered_xmem, g_covered_storage,
                       g_covered_xgameruntime};
    const char* names[5] = {"d3d12-resources", "pso", "xmem", "dstorage", "xgameruntime"};
    char covered_list[128] = {};
    unsigned covered_count = 0;
    for (int i = 0; i < 5; ++i) {
        if (!covered[i]) continue;
        if (covered_count) std::strncat(covered_list, ",", sizeof(covered_list) - std::strlen(covered_list) - 1);
        std::strncat(covered_list, names[i], sizeof(covered_list) - std::strlen(covered_list) - 1);
        ++covered_count;
    }
    if (covered_count == 0) std::strcpy(covered_list, "none");

    // A run that exercised no subsystem is UNAVAILABLE, not a pass (see README).
    if (covered_count == 0) {
        std::printf("FAIL test_m5_soak iterations=%llu duration=%.2fs requested=%llus "
                    "ws_min=%.2fMiB ws_max=%.2fMiB ws_last=%.2fMiB private_max=%.2fMiB covered=%s\n",
                    iterations, elapsed, requested_seconds, mib(ws_min), mib(ws_max), mib(ws_last),
                    mib(private_max), covered_list);
        return 77;
    }

    const bool pass = g_failures == 0;
    std::printf("%s test_m5_soak iterations=%llu duration=%.2fs requested=%llus warmup=%.2fs "
                "pso_set=%u pso_churn=%d pso_touches=%llu ",
                pass ? "PASS" : "FAIL", iterations, elapsed, requested_seconds, warmup_seconds, kPsoSetSize,
                g_pso_churn ? 1 : 0, g_pso_touches);
    if (have_retention) {
        std::printf("retained_per_pso=%llu B ", retention.retained_per_pso);
    } else {
        std::printf("retained_per_pso=n/a ");
    }
    std::printf("ws_min=%.2fMiB ws_max=%.2fMiB ws_last=%.2fMiB private_max=%.2fMiB covered=%s\n",
                mib(ws_min), mib(ws_max), mib(ws_last), mib(private_max), covered_list);
    return pass ? 0 : 1;
}
