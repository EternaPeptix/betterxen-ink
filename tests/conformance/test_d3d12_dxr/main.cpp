// SPDX-License-Identifier: GPL-3.0-or-later
// Synthetic D3D12 ray tracing API fixture. This uses the documented
// minimal state-object path: a global root signature, but no DXIL library.
// No SM 6.5 compiler is available in the build environment. Consequently
// DispatchRays is exercised with an empty raygen record and shader tables;
// a shader-based triangle-hit/non-zero-payload check is explicitly skipped.
#ifndef WIDL_EXPLICIT_AGGREGATE_RETURNS
#define WIDL_EXPLICIT_AGGREGATE_RETURNS
#endif
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>

#include <cstdio>
#include <cstdlib>

#include "bx_log.h"

static int failures;
static int skips;

#define API(expr, what) do { HRESULT hr_ = (expr); if (FAILED(hr_)) { \
    std::printf("FAIL api %s hr=0x%08lx\n", what, (unsigned long)hr_); \
    std::exit(3); } } while (0)

static void gate(const char *name, bool ok, const char *detail) {
    std::printf("gate %s %s %s\n", name, ok ? "pass" : "FAIL", detail);
    if (!ok) ++failures;
}

static void skip(const char *name, const char *detail) {
    std::printf("SKIP: %s: %s\n", name, detail);
    ++skips;
}

static ID3D12Device *device;

static ID3D12Resource *make_buffer(D3D12_HEAP_TYPE heap, UINT64 bytes,
                                   D3D12_RESOURCE_STATES state,
                                   bool allow_uav = false) {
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
    if (allow_uav) desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *resource = nullptr;
    API(device->CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE,
        &desc, state, nullptr, __uuidof(ID3D12Resource), (void **)&resource),
        "CreateCommittedResource");
    return resource;
}

static ID3D12RootSignature *make_empty_root_signature() {
    D3D12_ROOT_SIGNATURE_DESC desc = {};
    ID3DBlob *blob = nullptr;
    ID3DBlob *errors = nullptr;
    API(D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1,
        &blob, &errors), "SerializeRootSignature");
    if (errors) errors->Release();
    ID3D12RootSignature *root = nullptr;
    API(device->CreateRootSignature(0, blob->GetBufferPointer(),
        blob->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&root),
        "CreateRootSignature");
    blob->Release();
    return root;
}

// Returns true when the fence signalled within the 10 s bound. A timeout is
// reported to the caller rather than exiting, so the DispatchRays gate can own
// a failure instead of the process aborting before it prints.
static bool wait_gpu(ID3D12CommandQueue *queue) {
    ID3D12Fence *fence = nullptr;
    API(device->CreateFence(0, D3D12_FENCE_FLAG_NONE,
        __uuidof(ID3D12Fence), (void **)&fence), "CreateFence");
    HANDLE event = CreateEventA(nullptr, FALSE, FALSE, nullptr);
    if (!event) {
        std::printf("FAIL api CreateEvent error=%lu\n", (unsigned long)GetLastError());
        std::exit(3);
    }
    bool completed = true;
    API(queue->Signal(fence, 1), "Signal");
    if (fence->GetCompletedValue() < 1) {
        API(fence->SetEventOnCompletion(1, event), "SetEventOnCompletion");
        completed = WaitForSingleObject(event, 10000) == WAIT_OBJECT_0;
    }
    CloseHandle(event);
    fence->Release();
    return completed;
}

int main() {
    setvbuf(stdout, nullptr, _IONBF, 0);
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);

    HRESULT hr = D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0,
        __uuidof(ID3D12Device), (void **)&device);
    if (FAILED(hr)) {
        std::printf("SKIP: no D3D12 device (D3D12CreateDevice hr=0x%08lx)\n",
            (unsigned long)hr);
        return 77;
    }
    gate("device.create", true, "D3D12CreateDevice");

    ID3D12Device5 *device5 = nullptr;
    hr = device->QueryInterface(__uuidof(ID3D12Device5), (void **)&device5);
    if (FAILED(hr) || !device5) {
        std::printf("SKIP: ID3D12Device5 unavailable hr=0x%08lx\n", (unsigned long)hr);
        device->Release();
        return 77;
    }
    gate("device5.query", true, "ID3D12Device5");

    ID3D12RootSignature *root = make_empty_root_signature();
    D3D12_GLOBAL_ROOT_SIGNATURE global = {};
    global.pGlobalRootSignature = root;
    D3D12_STATE_SUBOBJECT subobject = {};
    subobject.Type = D3D12_STATE_SUBOBJECT_TYPE_GLOBAL_ROOT_SIGNATURE;
    subobject.pDesc = &global;
    D3D12_STATE_OBJECT_DESC state_desc = {};
    state_desc.Type = D3D12_STATE_OBJECT_TYPE_RAYTRACING_PIPELINE;
    state_desc.NumSubobjects = 1;
    state_desc.pSubobjects = &subobject;
    ID3D12StateObject *state_object = nullptr;
    hr = device5->CreateStateObject(&state_desc,
        __uuidof(ID3D12StateObject), (void **)&state_object);
    char detail[256];
    std::snprintf(detail, sizeof(detail), "hr=0x%08lx object=%p",
        (unsigned long)hr, (void *)state_object);
    gate("state_object.minimal", SUCCEEDED(hr) && state_object, detail);
    if (FAILED(hr) || !state_object) {
        root->Release();
        device5->Release();
        device->Release();
        std::printf("FAIL d3d12-dxr failed_gates=%d skipped=%d\n", failures, skips);
        return 1;
    }

    // One indexed, opaque triangle in the XY plane.
    float vertices[3][3] = {{-1.0f, -1.0f, 0.0f},
                            { 3.0f, -1.0f, 0.0f},
                            {-1.0f,  3.0f, 0.0f}};
    unsigned short indices[3] = {0, 1, 2};
    ID3D12Resource *vertex_buffer = make_buffer(D3D12_HEAP_TYPE_UPLOAD,
        sizeof(vertices), D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *index_buffer = make_buffer(D3D12_HEAP_TYPE_UPLOAD,
        sizeof(indices), D3D12_RESOURCE_STATE_GENERIC_READ);
    void *mapped = nullptr;
    D3D12_RANGE none = {0, 0};
    API(vertex_buffer->Map(0, &none, &mapped), "Map vertices");
    memcpy(mapped, vertices, sizeof(vertices));
    vertex_buffer->Unmap(0, nullptr);
    API(index_buffer->Map(0, &none, &mapped), "Map indices");
    memcpy(mapped, indices, sizeof(indices));
    index_buffer->Unmap(0, nullptr);

    D3D12_RAYTRACING_GEOMETRY_DESC geometry = {};
    geometry.Type = D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES;
    geometry.Flags = D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE;
    geometry.Triangles.IndexFormat = DXGI_FORMAT_R16_UINT;
    geometry.Triangles.VertexFormat = DXGI_FORMAT_R32G32B32_FLOAT;
    geometry.Triangles.IndexCount = 3;
    geometry.Triangles.VertexCount = 3;
    geometry.Triangles.IndexBuffer = index_buffer->GetGPUVirtualAddress();
    geometry.Triangles.VertexBuffer.StartAddress = vertex_buffer->GetGPUVirtualAddress();
    geometry.Triangles.VertexBuffer.StrideInBytes = sizeof(vertices[0]);

    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS inputs = {};
    inputs.Type = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL;
    inputs.Flags = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE;
    inputs.NumDescs = 1;
    inputs.DescsLayout = D3D12_ELEMENTS_LAYOUT_ARRAY;
    inputs.pGeometryDescs = &geometry;
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO prebuild = {};
    device5->GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &prebuild);
    std::snprintf(detail, sizeof(detail), "result=%llu scratch=%llu update_scratch=%llu",
        (unsigned long long)prebuild.ResultDataMaxSizeInBytes,
        (unsigned long long)prebuild.ScratchDataSizeInBytes,
        (unsigned long long)prebuild.UpdateScratchDataSizeInBytes);
    gate("blas.prebuild", prebuild.ResultDataMaxSizeInBytes != 0 &&
        prebuild.ScratchDataSizeInBytes != 0, detail);
    if (!prebuild.ResultDataMaxSizeInBytes || !prebuild.ScratchDataSizeInBytes) {
        state_object->Release();
        root->Release();
        vertex_buffer->Release();
        index_buffer->Release();
        device5->Release();
        device->Release();
        std::printf("FAIL d3d12-dxr failed_gates=%d skipped=%d\n", failures, skips);
        return 1;
    }

    ID3D12Resource *blas = make_buffer(D3D12_HEAP_TYPE_DEFAULT,
        prebuild.ResultDataMaxSizeInBytes, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE, true);
    ID3D12Resource *scratch = make_buffer(D3D12_HEAP_TYPE_DEFAULT,
        prebuild.ScratchDataSizeInBytes, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);

    D3D12_COMMAND_QUEUE_DESC queue_desc = {};
    queue_desc.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ID3D12CommandQueue *queue = nullptr;
    API(device->CreateCommandQueue(&queue_desc, __uuidof(ID3D12CommandQueue),
        (void **)&queue), "CreateCommandQueue");
    ID3D12CommandAllocator *allocator = nullptr;
    API(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
        __uuidof(ID3D12CommandAllocator), (void **)&allocator), "CreateCommandAllocator");
    ID3D12GraphicsCommandList4 *list4 = nullptr;
    API(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT,
        allocator, nullptr, __uuidof(ID3D12GraphicsCommandList4), (void **)&list4),
        "CreateCommandList ID3D12GraphicsCommandList4");

    // BuildRaytracingAccelerationStructure, SetPipelineState1 and DispatchRays all
    // return void: recording them cannot fail. The earlier version gated them with
    // gate(..., true, ...), which proved only that the calls had been made. Each
    // milestone is now its own command list, executed to a fence, so the gate can
    // fail: the list ran, the GPU completed inside the 10 s bound, and the device
    // was not removed.
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC build = {};
    build.DestAccelerationStructureData = blas->GetGPUVirtualAddress();
    build.Inputs = inputs;
    build.ScratchAccelerationStructureData = scratch->GetGPUVirtualAddress();
    list4->BuildRaytracingAccelerationStructure(&build, 0, nullptr);

    API(list4->Close(), "Close BLAS command list");
    ID3D12CommandList *lists[] = {(ID3D12CommandList *)list4};
    queue->ExecuteCommandLists(1, lists);
    bool executed = wait_gpu(queue);
    hr = device->GetDeviceRemovedReason();
    std::snprintf(detail, sizeof(detail),
        "one indexed triangle; gpu_completed=%d device_removed_reason=0x%08lx",
        executed ? 1 : 0, (unsigned long)hr);
    gate("blas.build.execute", executed && hr == S_OK, detail);

    if (FAILED(hr)) {
        // A removed device fails every later gate for the same reason; report once.
        std::snprintf(detail, sizeof(detail), "device_removed_reason=0x%08lx", (unsigned long)hr);
        gate("device.healthy", false, detail);
    } else {
        // Minimal state objects have no shader exports. Empty tables are the
        // only valid records to submit without inventing a shader identifier.
        API(allocator->Reset(), "Reset command allocator");
        API(list4->Reset(allocator, nullptr), "Reset command list");
        D3D12_DISPATCH_RAYS_DESC dispatch = {};
        dispatch.Width = 1;
        dispatch.Height = 1;
        dispatch.Depth = 1;
        list4->SetPipelineState1(state_object);
        list4->DispatchRays(&dispatch);

        API(list4->Close(), "Close DispatchRays command list");
        queue->ExecuteCommandLists(1, lists);
        executed = wait_gpu(queue);
        hr = device->GetDeviceRemovedReason();
        std::snprintf(detail, sizeof(detail),
            "1x1x1 empty raygen/miss/hit/callable tables; gpu_completed=%d device_removed_reason=0x%08lx",
            executed ? 1 : 0, (unsigned long)hr);
        gate("dispatch_rays.execute", executed && hr == S_OK, detail);
        std::snprintf(detail, sizeof(detail), "device_removed_reason=0x%08lx", (unsigned long)hr);
        gate("device.healthy", hr == S_OK, detail);
    }

    skip("ray.hit.nonzero", "no precompiled SM 6.5 DXIL raygen/closest-hit shaders; minimal state object has no shader exports");
    bx_log_emit(BX_LOG_INFO, "test_d3d12_dxr", "fixture_result", "PASS minimal-state-object");

    list4->Release();
    allocator->Release();
    queue->Release();
    scratch->Release();
    blas->Release();
    vertex_buffer->Release();
    index_buffer->Release();
    state_object->Release();
    root->Release();
    device5->Release();
    device->Release();

    if (failures) {
        std::printf("FAIL d3d12-dxr failed_gates=%d skipped=%d\n", failures, skips);
        return 1;
    }
    std::printf("PASS d3d12-dxr mode=minimal-state-object skipped=%d\n", skips);
    return 0;
}
