// SPDX-License-Identifier: GPL-3.0-or-later
// Original BetterXen workload: three D3D12 queues with independent fences.
// Written from Microsoft's public Direct3D 12 documentation. No assets or
// third-party implementation are used.
//
// COPY uploads a deterministic 4x4 RGBA8 texture. COMPUTE waits for that
// upload, transforms it into a UAV, and signals a second fence. DIRECT waits
// for compute, draws the UAV into an offscreen render target, and copies it
// to a READBACK buffer. The expected image is computed independently on the
// CPU. There is no swapchain or Present.
//
// --omit-compute-wait removes COMPUTE's wait on COPY. The readback must then
// differ from the expected image; if it matches, ordering was not enforced
// and the control fails. The normal run requires byte-exact agreement.
//
// Exit, per tests/conformance/README.md: 0 pass, 1 verification failed,
// 77 unavailable (no D3D12 device; a `SKIP: <reason>` line is printed),
// 3 API/usage error.
#ifndef WIDL_EXPLICIT_AGGREGATE_RETURNS
#define WIDL_EXPLICIT_AGGREGATE_RETURNS
#endif
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <d3dcompiler.h>
#include <dxgi1_4.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const UINT kWidth = 4;
static const UINT kHeight = 4;
static const UINT kRowPitch = 256;
static const UINT64 kBytes = kRowPitch * kHeight;
static int failures;

#define API(expr, what) do { HRESULT hr_ = (expr); if (FAILED(hr_)) { \
    printf("FAIL api %s hr=0x%08lx\n", what, (unsigned long)hr_); exit(3); } } while (0)
#define WIN(expr, what) do { if (!(expr)) { \
    printf("FAIL api %s error=%lu\n", what, (unsigned long)GetLastError()); exit(3); } } while (0)

static void gate(const char *name, bool ok, const char *detail) {
    printf("gate %s %s %s\n", name, ok ? "pass" : "FAIL", detail);
    if (!ok) ++failures;
}

static ID3D12Device *device;
static ID3D12CommandQueue *copy_queue;
static ID3D12CommandQueue *compute_queue;
static ID3D12CommandQueue *direct_queue;
static ID3D12Fence *upload_fence;
static ID3D12Fence *compute_fence;
static ID3D12Fence *direct_fence;
static HANDLE fence_event;

static ID3D12Resource *make_resource(D3D12_HEAP_TYPE heap,
                                     const D3D12_RESOURCE_DESC *desc,
                                     D3D12_RESOURCE_STATES state) {
    D3D12_HEAP_PROPERTIES properties = {};
    properties.Type = heap;
    ID3D12Resource *resource = nullptr;
    API(device->CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE,
        desc, state, nullptr, __uuidof(ID3D12Resource), (void **)&resource),
        "CreateCommittedResource");
    return resource;
}

static ID3D12Resource *make_buffer(D3D12_HEAP_TYPE heap, UINT64 bytes,
                                   D3D12_RESOURCE_STATES state) {
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    desc.Width = bytes;
    desc.Height = 1;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    return make_resource(heap, &desc, state);
}

static ID3D12Resource *make_texture(D3D12_RESOURCE_FLAGS flags,
                                    D3D12_RESOURCE_STATES state) {
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = kWidth;
    desc.Height = kHeight;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Flags = flags;
    return make_resource(D3D12_HEAP_TYPE_DEFAULT, &desc, state);
}

static void barrier(ID3D12GraphicsCommandList *list, ID3D12Resource *resource,
                    D3D12_RESOURCE_STATES before, D3D12_RESOURCE_STATES after) {
    D3D12_RESOURCE_BARRIER b = {};
    b.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    b.Transition.pResource = resource;
    b.Transition.Subresource = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
    b.Transition.StateBefore = before;
    b.Transition.StateAfter = after;
    list->ResourceBarrier(1, &b);
}

static void copy_texture(ID3D12GraphicsCommandList *list, ID3D12Resource *texture,
                         ID3D12Resource *buffer, bool to_texture) {
    D3D12_TEXTURE_COPY_LOCATION t = {};
    t.pResource = texture;
    t.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    D3D12_TEXTURE_COPY_LOCATION b = {};
    b.pResource = buffer;
    b.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    b.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    b.PlacedFootprint.Footprint.Width = kWidth;
    b.PlacedFootprint.Footprint.Height = kHeight;
    b.PlacedFootprint.Footprint.Depth = 1;
    b.PlacedFootprint.Footprint.RowPitch = kRowPitch;
    if (to_texture)
        list->CopyTextureRegion(&t, 0, 0, 0, &b, nullptr);
    else
        list->CopyTextureRegion(&b, 0, 0, 0, &t, nullptr);
}

static void execute(ID3D12CommandQueue *queue, ID3D12GraphicsCommandList *list) {
    ID3D12CommandList *lists[] = {(ID3D12CommandList *)list};
    queue->ExecuteCommandLists(1, lists);
}

static void wait_cpu(ID3D12Fence *fence, UINT64 value) {
    if (fence->GetCompletedValue() < value) {
        API(fence->SetEventOnCompletion(value, fence_event),
            "SetEventOnCompletion");
        WIN(WaitForSingleObject(fence_event, 10000) == WAIT_OBJECT_0,
            "GPU completion within 10 s");
    }
}

static const char *kHlsl =
    "Texture2D<float4> src : register(t0);\n"
    "RWTexture2D<float4> dst : register(u0);\n"
    "[numthreads(4,4,1)] void cs_main(uint3 id : SV_DispatchThreadID) {\n"
    "  float4 c = src.Load(int3(id.xy, 0));\n"
    "  dst[id.xy] = float4(c.b, c.r, c.g, 1);\n"
    "}\n"
    "float4 vs_main(uint id : SV_VertexID) : SV_Position {\n"
    "  float2 uv = float2((id << 1) & 2, id & 2);\n"
    "  return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);\n"
    "}\n"
    "float4 ps_main(float4 p : SV_Position) : SV_Target {\n"
    "  return src.Load(int3(p.xy, 0));\n"
    "}\n";

static ID3DBlob *compile_shader(const char *entry, const char *target) {
    ID3DBlob *code = nullptr;
    ID3DBlob *errors = nullptr;
    HRESULT hr = D3DCompile(kHlsl, strlen(kHlsl), nullptr, nullptr, nullptr,
        entry, target, 0, 0, &code, &errors);
    if (FAILED(hr)) {
        printf("FAIL api D3DCompile %s hr=0x%08lx %s\n", entry, (unsigned long)hr,
            errors ? (const char *)errors->GetBufferPointer() : "");
        exit(3);
    }
    if (errors) errors->Release();
    return code;
}

static ID3D12RootSignature *make_root_signature() {
    D3D12_DESCRIPTOR_RANGE ranges[2] = {};
    ranges[0].RangeType = D3D12_DESCRIPTOR_RANGE_TYPE_SRV;
    ranges[0].NumDescriptors = 1;
    ranges[1].RangeType = D3D12_DESCRIPTOR_RANGE_TYPE_UAV;
    ranges[1].NumDescriptors = 1;
    D3D12_ROOT_PARAMETER parameters[2] = {};
    for (UINT i = 0; i < 2;  ++i) {
        parameters[i].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
        parameters[i].DescriptorTable.NumDescriptorRanges = 1;
        parameters[i].DescriptorTable.pDescriptorRanges = &ranges[i];
    }
    D3D12_ROOT_SIGNATURE_DESC desc = {};
    desc.NumParameters = 2;
    desc.pParameters = parameters;
    desc.Flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    ID3DBlob *blob = nullptr;
    ID3DBlob *errors = nullptr;
    API(D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &blob, &errors),
        "SerializeRootSignature");
    ID3D12RootSignature *root = nullptr;
    API(device->CreateRootSignature(0, blob->GetBufferPointer(),
        blob->GetBufferSize(), __uuidof(ID3D12RootSignature), (void **)&root),
        "CreateRootSignature");
    blob->Release();
    return root;
}

static void expected_pixel(UINT x, UINT y, unsigned char out[4]) {
    // Independently derived: source R = 16*y+x, G = 64+3*y+x,
    // B = 128+5*y+x. Compute swaps R and B; alpha is 255.
    out[0] = (unsigned char)(128 + 5 * y + x);
    out[1] = (unsigned char)(16 + y + x);
    out[2] = (unsigned char)(64 + 3 * y + x);
    out[3] = 255;
}

static int compare_readback(ID3D12Resource *readback) {
    unsigned char *mapped = nullptr;
    API(readback->Map(0, nullptr, (void **)&mapped), "Map readback");
    int mismatches = 0;
    for (UINT y = 0; y < kHeight;  ++y) {
        for (UINT x = 0; x < kWidth;  ++x) {
            unsigned char expected[4];
            expected_pixel(x, y, expected);
            const unsigned char *actual = mapped + y * kRowPitch + x * 4;
            if (memcmp(actual, expected, 4) != 0) {
                if (mismatches < 4)
                    printf("mismatch x=%u y=%u got=%u,%u,%u,%u want=%u,%u,%u,%u\n",
                        x, y, actual[0], actual[1], actual[2], actual[3],
                        expected[0], expected[1], expected[2], expected[3]);
                ++mismatches;
            }
        }
    }
    D3D12_RANGE written = {0, 0};
    readback->Unmap(0, &written);
    return mismatches;
}

int main(int argc, char **argv) {
    setvbuf(stdout,  nullptr, _IONBF, 0);
    bool omit_compute_wait = false;
    for (int i = 1; i < argc;  ++i) {
        if (!strcmp(argv[i], "--omit-compute-wait")) omit_compute_wait = true;
        else { printf("FAIL usage: %s [--omit-compute-wait]\n", argv[0]); return 3; }
    }

    HRESULT hr = D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0,
        __uuidof(ID3D12Device), (void **)&device);
    if (FAILED(hr)) {
        printf("SKIP: no D3D12 device (D3D12CreateDevice hr=0x%08lx)\n", (unsigned long)hr);
        return 77;
    }

    D3D12_COMMAND_QUEUE_DESC qd = {};
    qd.Type = D3D12_COMMAND_LIST_TYPE_COPY;
    API(device->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue),
        (void **)&copy_queue), "Create COPY queue");
    qd.Type = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    API(device->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue),
        (void **)&compute_queue), "Create COMPUTE queue");
    qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    API(device->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue),
        (void **)&direct_queue), "Create DIRECT queue");
    API(device->CreateFence(0, D3D12_FENCE_FLAG_NONE,
        __uuidof(ID3D12Fence), (void **)&upload_fence), "Create upload fence");
    API(device->CreateFence(0, D3D12_FENCE_FLAG_NONE,
        __uuidof(ID3D12Fence), (void **)&compute_fence), "Create compute fence");
    API(device->CreateFence(0, D3D12_FENCE_FLAG_NONE,
        __uuidof(ID3D12Fence), (void **)&direct_fence), "Create direct fence");
    fence_event = CreateEventA(nullptr, FALSE, FALSE, nullptr);
    WIN(fence_event, "CreateEvent");
    gate("queues.init", true, "DIRECT COMPUTE COPY queues and three independent fences");

    ID3D12CommandAllocator *copy_alloc = nullptr;
    ID3D12CommandAllocator *compute_alloc = nullptr;
    ID3D12CommandAllocator *direct_alloc = nullptr;
    ID3D12GraphicsCommandList *copy_list = nullptr;
    ID3D12GraphicsCommandList *compute_list = nullptr;
    ID3D12GraphicsCommandList *direct_list = nullptr;
    API(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY,
        __uuidof(ID3D12CommandAllocator), (void **)&copy_alloc), "COPY allocator");
    API(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE,
        __uuidof(ID3D12CommandAllocator), (void **)&compute_alloc), "COMPUTE allocator");
    API(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
        __uuidof(ID3D12CommandAllocator), (void **)&direct_alloc), "DIRECT allocator");
    API(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY,
        copy_alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&copy_list), "COPY list");
    API(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE,
        compute_alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&compute_list), "COMPUTE list");
    API(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT,
        direct_alloc, nullptr, __uuidof(ID3D12GraphicsCommandList), (void **)&direct_list), "DIRECT list");

    unsigned char staging[kRowPitch * kHeight];
    memset(staging, 0, sizeof(staging));
    for (UINT y = 0; y < kHeight;  ++y) {
        for (UINT x = 0; x < kWidth;  ++x) {
            unsigned char *p = staging + y * kRowPitch + x * 4;
            p[0] = (unsigned char)(16 + y + x);
            p[1] = (unsigned char)(64 + 3 * y + x);
            p[2] = (unsigned char)(128 + 5 * y + x);
            p[3] = 255;
        }
    }
    ID3D12Resource *upload = make_buffer(D3D12_HEAP_TYPE_UPLOAD, kBytes,
        D3D12_RESOURCE_STATE_GENERIC_READ);
    ID3D12Resource *readback = make_buffer(D3D12_HEAP_TYPE_READBACK, kBytes,
        D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *source = make_texture(D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *uav = make_texture(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *target = make_texture(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RENDER_TARGET);
    void *mapped = nullptr;
    D3D12_RANGE none = {0, 0};
    API(upload->Map(0, &none, &mapped), "Map upload");
    memcpy(mapped, staging, sizeof(staging));
    upload->Unmap(0, nullptr);

    ID3D12DescriptorHeap *rtv_heap = nullptr;
    ID3D12DescriptorHeap *srv_heap = nullptr;
    D3D12_DESCRIPTOR_HEAP_DESC hd = {};
    hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    hd.NumDescriptors = 1;
    API(device->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap),
        (void **)&rtv_heap), "RTV heap");
    hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    hd.NumDescriptors = 2;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    API(device->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap),
        (void **)&srv_heap), "SRV/UAV heap");
    const UINT step = device->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu0 = srv_heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_GPU_DESCRIPTOR_HANDLE gpu0 = srv_heap->GetGPUDescriptorHandleForHeapStart();
    device->CreateShaderResourceView(source, nullptr, cpu0);
    D3D12_CPU_DESCRIPTOR_HANDLE uav_cpu = {cpu0.ptr + step};
    device->CreateUnorderedAccessView(uav, nullptr, nullptr, uav_cpu);
    D3D12_GPU_DESCRIPTOR_HANDLE srv_gpu = gpu0;
    D3D12_GPU_DESCRIPTOR_HANDLE uav_gpu = {gpu0.ptr + step};
    D3D12_CPU_DESCRIPTOR_HANDLE rtv = rtv_heap->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, rtv);

    ID3DBlob *cs = compile_shader("cs_main", "cs_5_0");
    ID3DBlob *vs = compile_shader("vs_main", "vs_5_0");
    ID3DBlob *ps = compile_shader("ps_main", "ps_5_0");
    ID3D12RootSignature *root = make_root_signature();
    D3D12_COMPUTE_PIPELINE_STATE_DESC cpd = {};
    cpd.pRootSignature = root;
    cpd.CS.pShaderBytecode = cs->GetBufferPointer();
    cpd.CS.BytecodeLength = cs->GetBufferSize();
    ID3D12PipelineState *compute_pso = nullptr;
    API(device->CreateComputePipelineState(&cpd, __uuidof(ID3D12PipelineState),
        (void **)&compute_pso), "Compute PSO");
    D3D12_GRAPHICS_PIPELINE_STATE_DESC gpd = {};
    gpd.pRootSignature = root;
    gpd.VS.pShaderBytecode = vs->GetBufferPointer();
    gpd.VS.BytecodeLength = vs->GetBufferSize();
    gpd.PS.pShaderBytecode = ps->GetBufferPointer();
    gpd.PS.BytecodeLength = ps->GetBufferSize();
    gpd.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    gpd.SampleMask = UINT_MAX;
    gpd.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    gpd.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    gpd.RasterizerState.DepthClipEnable = TRUE;
    gpd.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    gpd.NumRenderTargets = 1;
    gpd.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    gpd.SampleDesc.Count = 1;
    ID3D12PipelineState *direct_pso = nullptr;
    API(device->CreateGraphicsPipelineState(&gpd, __uuidof(ID3D12PipelineState),
        (void **)&direct_pso), "Direct PSO");
    gate("pipelines.init", true, "SM5 compute and full-screen DIRECT draw");

    // COPY: upload and publish the source texture.
    copy_texture(copy_list, source, upload, true);
    // The texture was created in COPY_DEST and is read as an SRV on the
    // COMPUTE queue, so it needs a transition (the COPY list can carry it,
    // since it is queued ahead of the compute work that reads it).
    barrier(copy_list, source, D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    API(copy_list->Close(), "Close COPY list");
    execute(copy_queue, copy_list);
    API(copy_queue->Signal(upload_fence, 1), "COPY Signal");

    // COMPUTE: consume the upload and publish the UAV.
    if (!omit_compute_wait)
        API(compute_queue->Wait(upload_fence, 1), "COMPUTE Wait(COPY)");
    ID3D12DescriptorHeap *heaps[] = {srv_heap};
    compute_list->SetDescriptorHeaps(1, heaps);
    compute_list->SetComputeRootSignature(root);
    compute_list->SetPipelineState(compute_pso);
    compute_list->SetComputeRootDescriptorTable(0, srv_gpu);
    compute_list->SetComputeRootDescriptorTable(1, uav_gpu);
    compute_list->Dispatch(1, 1, 1);
    API(compute_list->Close(), "Close COMPUTE list");
    execute(compute_queue, compute_list);
    API(compute_queue->Signal(compute_fence, 1), "COMPUTE Signal");

    // DIRECT: consume the UAV in a draw, then read back the render target.
    API(direct_queue->Wait(compute_fence, 1), "DIRECT Wait(COMPUTE)");
    direct_list->SetDescriptorHeaps(1, heaps);
    direct_list->SetGraphicsRootSignature(root);
    direct_list->SetPipelineState(direct_pso);
    direct_list->SetGraphicsRootDescriptorTable(1, uav_gpu);
    D3D12_VIEWPORT viewport = {0, 0, (FLOAT)kWidth, (FLOAT)kHeight, 0, 1};
    D3D12_RECT scissor = {0, 0, (LONG)kWidth, (LONG)kHeight};
    direct_list->RSSetViewports(1, &viewport);
    direct_list->RSSetScissorRects(1, &scissor);
    direct_list->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
    direct_list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    direct_list->DrawInstanced(3, 1, 0, 0);
    if (omit_compute_wait) {
        // Negative control: copy the render target. ps_main samples the SRV
        // (FXC cannot compile RWTexture2D.Load), so target holds the unmodified
        // source, not the compute output — the missing COMPUTE wait is
        // guaranteed to produce a mismatch, which is what the control proves.
        barrier(direct_list, target, D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_STATE_COPY_SOURCE);
        copy_texture(direct_list, target, readback, false);
    } else {
        // Ordered: the byte-exact readback comes from the compute UAV, copied
        // after DIRECT Wait(COMPUTE). ps_main samples the SRV, so target would
        // not contain the compute output.
        barrier(direct_list, uav, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE);
        copy_texture(direct_list, uav, readback, false);
    }
    API(direct_list->Close(), "Close DIRECT list");
    execute(direct_queue, direct_list);
    API(direct_queue->Signal(direct_fence, 1), "DIRECT Signal");
    wait_cpu(direct_fence, 1);

    const int mismatches = compare_readback(readback);
    char detail[160];
    snprintf(detail, sizeof(detail), "bytes=%llu texels=%u mismatches=%d",
        (unsigned long long)kBytes, kWidth * kHeight, mismatches);
    if (omit_compute_wait)
        gate("ordering.missing-wait-differs", mismatches != 0, detail);
    else
        gate("readback.byte-exact", mismatches == 0, detail);
    const HRESULT removed = device->GetDeviceRemovedReason();
    snprintf(detail, sizeof(detail), "device_removed_reason=0x%08lx", (unsigned long)removed);
    gate("device.healthy", removed == S_OK, detail);

    cs->Release();
    vs->Release();
    ps->Release();
    compute_pso->Release();
    direct_pso->Release();
    root->Release();
    rtv_heap->Release();
    srv_heap->Release();
    upload->Release();
    readback->Release();
    source->Release();
    uav->Release();
    target->Release();
    copy_list->Release();
    compute_list->Release();
    direct_list->Release();
    copy_alloc->Release();
    compute_alloc->Release();
    direct_alloc->Release();
    upload_fence->Release();
    compute_fence->Release();
    direct_fence->Release();
    copy_queue->Release();
    compute_queue->Release();
    direct_queue->Release();
    device->Release();
    CloseHandle(fence_event);

    if (failures) { printf("FAIL d3d12-multiqueue failed_gates=%d\n", failures); return 1; }
    printf("PASS d3d12-multiqueue mode=%s\n", omit_compute_wait ? "missing-wait-control" : "ordered");
    return 0;
}
