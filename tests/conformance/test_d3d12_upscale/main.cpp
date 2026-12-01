// SPDX-License-Identifier: GPL-3.0-or-later
// Original BetterXen workload: a synthetic upscaled 3D scene.
// Written from Microsoft's public Direct3D 12 documentation. No assets or
// third-party implementation are used.
//
// One DIRECT queue, one fence and two graphics passes:
//
//   1. SCENE draws a full-screen triangle with a gradient pixel shader into a
//      low-resolution 16x16 RGBA8 render target, using legacy D3DCompile with
//      vs_5_0/ps_5_0 (FXC-only; no RWTexture2D.Load and no SM 6.x anywhere).
//   2. UPSCALE binds that low-resolution texture as an SRV with a bilinear,
//      clamped SamplerState and draws the same full-screen triangle into a
//      64x64 RGBA8 render target. This is the synthetic stand-in for a title's
//      temporal upscaler: a pixel-shader sample pass, not a compute shader.
//
// The high-resolution target is barriered to COPY_SOURCE, copied into a
// READBACK buffer, mapped, and compared against an independently derived CPU
// model:
//
//   * The low-resolution scene is an exact gradient: pixel (x,y), at its
//     centre, outputs R=(x+0.5)/16, G=(y+0.5)/16, B=0.25, A=1.0.
//   * With a clamped bilinear sampler, high-res corner pixel (0,0) samples at
//     texel coordinate -3/8 and (63,63) at 15+3/8, so every tap clamps to the
//     corner texel and the corner colours are reproduced exactly. The four
//     corners are gated at delta 0.
//   * High-res (32,32) samples at texel coordinate 7.625, i.e. the bilinear
//     interpolation of the low-res centre texels 7/8 with weights 3/8 and 5/8.
//     That expected value is computed with integer arithmetic (all weights are
//     exact eighths) and the whole 64x64 image is checked the same way. Every
//     intermediate is a multiple of 1/64, so no UNORM8 conversion lands on a
//     .5 tie and exact bytes are mathematically determined; the fixture gates
//     exact agreement (tolerance 0) and measured max_delta=0 on D3DMetal.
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

static const UINT kLowWidth = 16;
static const UINT kLowHeight = 16;
static const UINT kHighWidth = 64;
static const UINT kHighHeight = 64;
static const UINT kRowPitch = 256;
static const UINT64 kLowBytes = (UINT64)kRowPitch * kLowHeight;
static const UINT64 kHighBytes = (UINT64)kRowPitch * kHighHeight;

// The low-res scene is a direct gradient and the bilinear weights are exact
// eighths with no .5 quantization ties, so both passes are gated byte-exact.
// The measured maximum delta is printed alongside the tolerance, so the
// evidence shows how much headroom the host actually used (0 on D3DMetal).
static const int kSceneTolerance = 0;
static const int kUpscaleTolerance = 0;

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
static ID3D12CommandQueue *direct_queue;
static ID3D12Fence *fence;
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

static ID3D12Resource *make_texture(UINT width, UINT height,
                                    D3D12_RESOURCE_FLAGS flags,
                                    D3D12_RESOURCE_STATES state) {
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = width;
    desc.Height = height;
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
                         ID3D12Resource *buffer, bool to_texture,
                         UINT width, UINT height) {
    D3D12_TEXTURE_COPY_LOCATION t = {};
    t.pResource = texture;
    t.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    D3D12_TEXTURE_COPY_LOCATION b = {};
    b.pResource = buffer;
    b.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    b.PlacedFootprint.Footprint.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    b.PlacedFootprint.Footprint.Width = width;
    b.PlacedFootprint.Footprint.Height = height;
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

static void wait_cpu(ID3D12Fence *f, UINT64 value) {
    if (f->GetCompletedValue() < value) {
        API(f->SetEventOnCompletion(value, fence_event), "SetEventOnCompletion");
        WIN(WaitForSingleObject(fence_event, 10000) == WAIT_OBJECT_0,
            "GPU completion within 10 s");
    }
}

// A single full-screen triangle (3 vertices, SV_VertexID) drives both passes.
// ps_scene is the gradient 3D-scene stand-in; ps_upscale is the synthetic
// upscaler: one bilinear texture sample at the pixel centre.
static const char *kHlsl =
    "float4 vs_main(uint id : SV_VertexID) : SV_Position {\n"
    "  float2 uv = float2((id << 1) & 2, id & 2);\n"
    "  return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);\n"
    "}\n"
    "float4 ps_scene(float4 p : SV_Position) : SV_Target {\n"
    "  float2 uv = p.xy / float2(16.0, 16.0);\n"
    "  return float4(uv.x, uv.y, 0.25, 1.0);\n"
    "}\n"
    "Texture2D<float4> low_res : register(t0);\n"
    "SamplerState linear_clamp : register(s0);\n"
    "float4 ps_upscale(float4 p : SV_Position) : SV_Target {\n"
    "  float2 uv = p.xy / float2(64.0, 64.0);\n"
    "  return low_res.Sample(linear_clamp, uv);\n"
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
    D3D12_DESCRIPTOR_RANGE range = {};
    range.RangeType = D3D12_DESCRIPTOR_RANGE_TYPE_SRV;
    range.NumDescriptors = 1;
    range.BaseShaderRegister = 0;
    range.RegisterSpace = 0;
    range.OffsetInDescriptorsFromTableStart = 0;
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable.NumDescriptorRanges = 1;
    parameter.DescriptorTable.pDescriptorRanges = &range;
    parameter.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_STATIC_SAMPLER_DESC sampler = {};
    sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_LINEAR;
    sampler.AddressU = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.AddressV = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.AddressW = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.MipLODBias = 0;
    sampler.MaxAnisotropy = 1;
    sampler.ComparisonFunc = D3D12_COMPARISON_FUNC_NEVER;
    sampler.BorderColor = D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK;
    sampler.MinLOD = 0;
    sampler.MaxLOD = D3D12_FLOAT32_MAX;
    sampler.ShaderRegister = 0;
    sampler.RegisterSpace = 0;
    sampler.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_ROOT_SIGNATURE_DESC desc = {};
    desc.NumParameters = 1;
    desc.pParameters = &parameter;
    desc.NumStaticSamplers = 1;
    desc.pStaticSamplers = &sampler;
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

static ID3D12PipelineState *make_pipeline(ID3D12RootSignature *root,
                                          ID3DBlob *vs, ID3DBlob *ps) {
    D3D12_GRAPHICS_PIPELINE_STATE_DESC desc = {};
    desc.pRootSignature = root;
    desc.VS.pShaderBytecode = vs->GetBufferPointer();
    desc.VS.BytecodeLength = vs->GetBufferSize();
    desc.PS.pShaderBytecode = ps->GetBufferPointer();
    desc.PS.BytecodeLength = ps->GetBufferSize();
    desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
    desc.SampleMask = UINT_MAX;
    desc.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    desc.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    desc.RasterizerState.DepthClipEnable = TRUE;
    desc.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    desc.NumRenderTargets = 1;
    desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    ID3D12PipelineState *pso = nullptr;
    API(device->CreateGraphicsPipelineState(&desc, __uuidof(ID3D12PipelineState),
        (void **)&pso), "Graphics PSO");
    return pso;
}

// Independent CPU model of the low-res scene: pixel (x,y) is drawn at its
// centre, and the gradient outputs R=(x+0.5)/16, G=(y+0.5)/16, B=0.25, A=1.
// UNORM8 quantization of these exactly representable floats is round(f*255);
// every quotient is a multiple of 1/32, never a .5 tie.
static unsigned char low_byte(UINT x, UINT y, int channel) {
    if (channel == 0) return (unsigned char)(((2 * x + 1) * 255 + 16) / 32);
    if (channel == 1) return (unsigned char)(((2 * y + 1) * 255 + 16) / 32);
    if (channel == 2) return 64;
    return 255;
}

// Bilinear tap pair for one axis, in exact eighths. The outer sample coordinate
// is t = (pixel + 0.5) * low_size / high_size - 0.5; for 16 -> 64 every frac
// is a multiple of 1/8, which the host's filter weights represent exactly.
static void sample_taps(UINT pixel, int *i0, int *i1, int *w0, int *w1) {
    const int denom = 2 * (int)kHighWidth;
    const int num = (2 * (int)pixel + 1) * (int)kLowWidth - (int)kHighWidth;
    int base = num / denom;
    int rem = num % denom;
    if (rem < 0) { rem += denom; --base; }
    const int frac8 = (rem * 8 + denom / 2) / denom;
    int lo = base;
    int hi = base + 1;
    if (lo < 0) lo = 0;
    if (hi < 0) hi = 0;
    if (lo >= (int)kLowWidth) lo = (int)kLowWidth - 1;
    if (hi >= (int)kLowWidth) hi = (int)kLowWidth - 1;
    *i0 = lo;
    *i1 = hi;
    *w0 = 8 - frac8;
    *w1 = frac8;
}

static void expected_high_pixel(UINT x, UINT y, unsigned char out[4]) {
    int x0, x1, wx0, wx1, y0, y1, wy0, wy1;
    sample_taps(x, &x0, &x1, &wx0, &wx1);
    sample_taps(y, &y0, &y1, &wy0, &wy1);
    for (int c = 0; c < 4;  ++c) {
        const int n =
            wx0 * wy0 * low_byte((UINT)x0, (UINT)y0, c) +
            wx1 * wy0 * low_byte((UINT)x1, (UINT)y0, c) +
            wx0 * wy1 * low_byte((UINT)x0, (UINT)y1, c) +
            wx1 * wy1 * low_byte((UINT)x1, (UINT)y1, c);
        out[c] = (unsigned char)((n + 32) / 64);
    }
}

static int channel_delta(const unsigned char *a, const unsigned char *b) {
    int max = 0;
    for (int c = 0; c < 4;  ++c) {
        int d = (int)a[c] - (int)b[c];
        if (d < 0) d = -d;
        if (d > max) max = d;
    }
    return max;
}

static void print_pixel_mismatch(const char *label, UINT x, UINT y,
                                 const unsigned char *got,
                                 const unsigned char *want) {
    printf("%s mismatch x=%u y=%u got=%u,%u,%u,%u want=%u,%u,%u,%u\n",
        label, x, y, got[0], got[1], got[2], got[3],
        want[0], want[1], want[2], want[3]);
}

static void check_scene(ID3D12Resource *readback) {
    unsigned char *mapped = nullptr;
    API(readback->Map(0, nullptr, (void **)&mapped), "Map low-res readback");
    int max_delta = 0;
    int mismatches = 0;
    for (UINT y = 0; y < kLowHeight;  ++y) {
        for (UINT x = 0; x < kLowWidth;  ++x) {
            unsigned char want[4];
            for (int c = 0; c < 4;  ++c) want[c] = low_byte(x, y, c);
            const unsigned char *got = mapped + y * kRowPitch + x * 4;
            const int delta = channel_delta(got, want);
            if (delta > 0) {
                if (mismatches < 4) print_pixel_mismatch("lowres", x, y, got, want);
                ++mismatches;
            }
            if (delta > max_delta) max_delta = delta;
        }
    }
    D3D12_RANGE written = {0, 0};
    readback->Unmap(0, &written);
    char detail[200];
    snprintf(detail, sizeof(detail),
        "pixels=%u max_delta=%d mismatches=%d tolerance=%d",
        kLowWidth * kLowHeight, max_delta, mismatches, kSceneTolerance);
    gate("scene.render_lowres", max_delta <= kSceneTolerance, detail);
}

static void check_highres(ID3D12Resource *readback) {
    unsigned char *mapped = nullptr;
    API(readback->Map(0, nullptr, (void **)&mapped), "Map high-res readback");

    // 1. The four corners must reproduce the low-res corner texels exactly:
    //    the clamped bilinear footprint collapses onto one texel there.
    static const UINT high_corners[4][2] = {
        {0, 0}, {kHighWidth - 1, 0}, {0, kHighHeight - 1},
        {kHighWidth - 1, kHighHeight - 1}};
    static const UINT low_corners[4][2] = {
        {0, 0}, {kLowWidth - 1, 0}, {0, kLowHeight - 1},
        {kLowWidth - 1, kLowHeight - 1}};
    int corner_max_delta = 0;
    for (int i = 0; i < 4;  ++i) {
        const UINT hx = high_corners[i][0];
        const UINT hy = high_corners[i][1];
        const UINT lx = low_corners[i][0];
        const UINT ly = low_corners[i][1];
        unsigned char want[4];
        for (int c = 0; c < 4;  ++c) want[c] = low_byte(lx, ly, c);
        const unsigned char *got = mapped + hy * kRowPitch + hx * 4;
        const int delta = channel_delta(got, want);
        if (delta > 0) print_pixel_mismatch("corner", hx, hy, got, want);
        if (delta > corner_max_delta) corner_max_delta = delta;
    }

    // 2. The centre: an even grid has no single centre pixel, so check the
    //    2x2 block around (32,32). (31,31) samples low coordinate 7.375 and
    //    (32,32) samples 7.625, both the bilinear interpolation of the low-res
    //    centre texels 7/8 (weights 5/8,3/8 and 3/8,5/8 respectively).
    int center_max_delta = 0;
    for (UINT y = kHighHeight / 2 - 1; y <= kHighHeight / 2;  ++y) {
        for (UINT x = kHighWidth / 2 - 1; x <= kHighWidth / 2;  ++x) {
            unsigned char want[4];
            expected_high_pixel(x, y, want);
            const unsigned char *got = mapped + y * kRowPitch + x * 4;
            const int delta = channel_delta(got, want);
            if (delta > 0) print_pixel_mismatch("center", x, y, got, want);
            if (delta > center_max_delta) center_max_delta = delta;
        }
    }

    // 3. Every high-res pixel, and draw coverage (the clear is transparent
    //    black; a full-screen draw leaves every alpha at 255).
    int max_delta = 0;
    int mismatches = 0;
    UINT covered = 0;
    for (UINT y = 0; y < kHighHeight;  ++y) {
        for (UINT x = 0; x < kHighWidth;  ++x) {
            unsigned char want[4];
            expected_high_pixel(x, y, want);
            const unsigned char *got = mapped + y * kRowPitch + x * 4;
            const int delta = channel_delta(got, want);
            if (delta > kUpscaleTolerance) {
                if (mismatches < 4) print_pixel_mismatch("highres", x, y, got, want);
                ++mismatches;
            }
            if (delta > max_delta) max_delta = delta;
            if (got[3] == 255) ++covered;
        }
    }
    D3D12_RANGE written = {0, 0};
    readback->Unmap(0, &written);

    char detail[240];
    snprintf(detail, sizeof(detail),
        "pixels=%u covered=%u lowres=%ux%u highres=%ux%u",
        kHighWidth * kHighHeight, covered, kLowWidth, kLowHeight,
        kHighWidth, kHighHeight);
    gate("upscale.to_highres", covered == kHighWidth * kHighHeight, detail);

    snprintf(detail, sizeof(detail),
        "corners=4/4 exact corner_max_delta=%d center=2x2@(%u,%u) "
        "center_max_delta=%d image_mismatches=%d max_delta=%d tolerance=%d",
        corner_max_delta, kHighWidth / 2 - 1, kHighHeight / 2 - 1,
        center_max_delta, mismatches, max_delta, kUpscaleTolerance);
    gate("readback.pixels-match",
        corner_max_delta == 0 && center_max_delta <= kUpscaleTolerance &&
            mismatches == 0,
        detail);
}

int main() {
    setvbuf(stdout, nullptr, _IONBF, 0);

    HRESULT hr = D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0,
        __uuidof(ID3D12Device), (void **)&device);
    if (FAILED(hr)) {
        printf("SKIP: no D3D12 device (D3D12CreateDevice hr=0x%08lx)\n",
            (unsigned long)hr);
        return 77;
    }

    D3D12_COMMAND_QUEUE_DESC qd = {};
    qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    API(device->CreateCommandQueue(&qd, __uuidof(ID3D12CommandQueue),
        (void **)&direct_queue), "Create DIRECT queue");
    API(device->CreateFence(0, D3D12_FENCE_FLAG_NONE,
        __uuidof(ID3D12Fence), (void **)&fence), "Create fence");
    fence_event = CreateEventA(nullptr, FALSE, FALSE, nullptr);
    WIN(fence_event, "CreateEvent");

    ID3D12CommandAllocator *low_alloc = nullptr;
    ID3D12CommandAllocator *high_alloc = nullptr;
    ID3D12GraphicsCommandList *low_list = nullptr;
    ID3D12GraphicsCommandList *high_list = nullptr;
    API(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
        __uuidof(ID3D12CommandAllocator), (void **)&low_alloc), "low allocator");
    API(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
        __uuidof(ID3D12CommandAllocator), (void **)&high_alloc), "high allocator");
    API(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT,
        low_alloc, nullptr, __uuidof(ID3D12GraphicsCommandList),
        (void **)&low_list), "low list");
    API(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT,
        high_alloc, nullptr, __uuidof(ID3D12GraphicsCommandList),
        (void **)&high_list), "high list");

    ID3D12Resource *low_readback = make_buffer(D3D12_HEAP_TYPE_READBACK, kLowBytes,
        D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *high_readback = make_buffer(D3D12_HEAP_TYPE_READBACK, kHighBytes,
        D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *low_texture = make_texture(kLowWidth, kLowHeight,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12Resource *high_texture = make_texture(kHighWidth, kHighHeight,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);

    ID3D12DescriptorHeap *rtv_heap = nullptr;
    ID3D12DescriptorHeap *srv_heap = nullptr;
    D3D12_DESCRIPTOR_HEAP_DESC hd = {};
    hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
    hd.NumDescriptors = 2;
    API(device->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap),
        (void **)&rtv_heap), "RTV heap");
    hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    hd.NumDescriptors = 1;
    hd.Flags = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
    API(device->CreateDescriptorHeap(&hd, __uuidof(ID3D12DescriptorHeap),
        (void **)&srv_heap), "SRV heap");
    const UINT rtv_step =
        device->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_CPU_DESCRIPTOR_HANDLE low_rtv = rtv_heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_CPU_DESCRIPTOR_HANDLE high_rtv = {low_rtv.ptr + rtv_step};
    device->CreateRenderTargetView(low_texture, nullptr, low_rtv);
    device->CreateRenderTargetView(high_texture, nullptr, high_rtv);
    device->CreateShaderResourceView(low_texture, nullptr,
        srv_heap->GetCPUDescriptorHandleForHeapStart());
    D3D12_GPU_DESCRIPTOR_HANDLE srv_gpu = srv_heap->GetGPUDescriptorHandleForHeapStart();

    ID3DBlob *vs = compile_shader("vs_main", "vs_5_0");
    ID3DBlob *scene_ps = compile_shader("ps_scene", "ps_5_0");
    ID3DBlob *upscale_ps = compile_shader("ps_upscale", "ps_5_0");
    ID3D12RootSignature *root = make_root_signature();
    ID3D12PipelineState *scene_pso = make_pipeline(root, vs, scene_ps);
    ID3D12PipelineState *upscale_pso = make_pipeline(root, vs, upscale_ps);

    // Pass 1: render the low-res scene, then read it back.
    D3D12_VIEWPORT low_viewport = {0, 0, (FLOAT)kLowWidth, (FLOAT)kLowHeight, 0, 1};
    D3D12_RECT low_scissor = {0, 0, (LONG)kLowWidth, (LONG)kLowHeight};
    low_list->RSSetViewports(1, &low_viewport);
    low_list->RSSetScissorRects(1, &low_scissor);
    low_list->OMSetRenderTargets(1, &low_rtv, FALSE, nullptr);
    const FLOAT clear[4] = {0, 0, 0, 0};
    low_list->ClearRenderTargetView(low_rtv, clear, 0, nullptr);
    low_list->SetGraphicsRootSignature(root);
    low_list->SetPipelineState(scene_pso);
    low_list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    low_list->DrawInstanced(3, 1, 0, 0);
    barrier(low_list, low_texture, D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COPY_SOURCE);
    copy_texture(low_list, low_texture, low_readback, false, kLowWidth, kLowHeight);
    API(low_list->Close(), "Close low list");
    execute(direct_queue, low_list);
    API(direct_queue->Signal(fence, 1), "Signal low-res pass");
    wait_cpu(fence, 1);
    check_scene(low_readback);

    // Pass 2: sample the low-res texture into the high-res target, then read
    // it back. The low-res texture is now a shader resource.
    barrier(high_list, low_texture, D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    ID3D12DescriptorHeap *heaps[] = {srv_heap};
    high_list->SetDescriptorHeaps(1, heaps);
    D3D12_VIEWPORT high_viewport = {0, 0, (FLOAT)kHighWidth, (FLOAT)kHighHeight, 0, 1};
    D3D12_RECT high_scissor = {0, 0, (LONG)kHighWidth, (LONG)kHighHeight};
    high_list->RSSetViewports(1, &high_viewport);
    high_list->RSSetScissorRects(1, &high_scissor);
    high_list->OMSetRenderTargets(1, &high_rtv, FALSE, nullptr);
    high_list->ClearRenderTargetView(high_rtv, clear, 0, nullptr);
    high_list->SetGraphicsRootSignature(root);
    high_list->SetPipelineState(upscale_pso);
    high_list->SetGraphicsRootDescriptorTable(0, srv_gpu);
    high_list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    high_list->DrawInstanced(3, 1, 0, 0);
    barrier(high_list, high_texture, D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_STATE_COPY_SOURCE);
    copy_texture(high_list, high_texture, high_readback, false, kHighWidth, kHighHeight);
    API(high_list->Close(), "Close high list");
    execute(direct_queue, high_list);
    API(direct_queue->Signal(fence, 2), "Signal high-res pass");
    wait_cpu(fence, 2);
    check_highres(high_readback);

    const HRESULT removed = device->GetDeviceRemovedReason();
    char detail[96];
    snprintf(detail, sizeof(detail), "device_removed_reason=0x%08lx",
        (unsigned long)removed);
    gate("device.healthy", removed == S_OK, detail);

    vs->Release();
    scene_ps->Release();
    upscale_ps->Release();
    scene_pso->Release();
    upscale_pso->Release();
    root->Release();
    rtv_heap->Release();
    srv_heap->Release();
    low_readback->Release();
    high_readback->Release();
    low_texture->Release();
    high_texture->Release();
    low_list->Release();
    high_list->Release();
    low_alloc->Release();
    high_alloc->Release();
    fence->Release();
    direct_queue->Release();
    device->Release();
    CloseHandle(fence_event);

    if (failures) {
        printf("FAIL test_d3d12-upscale failed_gates=%d\n", failures);
        return 1;
    }
    printf("PASS test_d3d12-upscale lowres=%ux%u highres=%ux%u tolerance=%d\n",
        kLowWidth, kLowHeight, kHighWidth, kHighHeight, kUpscaleTolerance);
    return 0;
}
