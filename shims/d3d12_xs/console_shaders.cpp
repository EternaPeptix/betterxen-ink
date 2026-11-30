#include "console_shaders.h"

#include <dxcapi.h>

#include <atomic>
#include <cstdarg>
#include <cstdio>
#include <cstring>
#include <cwchar>
#include <iterator>
#include <mutex>

#include "bx_log.h"
#include "bx_shader_bridge.h"

/*
 * Two optional libraries, loaded beside d3d12_xs.dll:
 *  - bx_shader_bridge.dll, which build-shims.sh stages next to every shim;
 *  - dxcompiler.dll, the GDK's DXC, which bx-cli stages for the target build.
 * Neither is required for d3d12_xs.dll to load: a missing one is a logged condition and the
 * console path stays off, leaving the per-stage gate's refusals exactly as they were.
 */

namespace {

using TranslateFn = bx_shader_status_t (*)(const uint8_t*, size_t, const uint8_t*, size_t,
                                          bx_shader_pair_translation_t*);
using FreeTranslationFn = void (*)(bx_shader_pair_translation_t*);

struct Tools {
    TranslateFn translate = nullptr;
    FreeTranslationFn release = nullptr;
    DxcCreateInstanceProc dxc = nullptr;
};

/* A library beside d3d12_xs.dll, where bx-cli stages the bridge and the compiler; otherwise by
 * the process's search path, since a shim loaded from the executable's own folder is not in the
 * staged one. */
HMODULE load_beside(const wchar_t* name) {
    HMODULE self = nullptr;
    wchar_t path[MAX_PATH];
    if (GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                               GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                           reinterpret_cast<LPCWSTR>(&load_beside), &self)) {
        const DWORD length = GetModuleFileNameW(self, path, MAX_PATH);
        wchar_t* slash = length && length < MAX_PATH ? std::wcsrchr(path, L'\\') : nullptr;
        if (slash && static_cast<size_t>(slash + 1 - path) + std::wcslen(name) + 1 <= MAX_PATH) {
            std::wcscpy(slash + 1, name);
            if (HMODULE module = LoadLibraryExW(path, nullptr, LOAD_WITH_ALTERED_SEARCH_PATH)) {
                return module;
            }
        }
    }
    return LoadLibraryW(name);
}

void log(bx_log_level_t level, const char* event, const char* fmt, ...) {
    char detail[700];
    va_list args;
    va_start(args, fmt);
    std::vsnprintf(detail, sizeof(detail), fmt, args);
    va_end(args);
    bx_log_emit(level, "d3d12_xs", event, detail);
}

Tools g_tools;
INIT_ONCE g_tools_once = INIT_ONCE_STATIC_INIT;

BOOL CALLBACK load_tools(PINIT_ONCE, PVOID, PVOID*) {
    if (HMODULE bridge = load_beside(L"bx_shader_bridge.dll")) {
        g_tools.translate = reinterpret_cast<TranslateFn>(
            reinterpret_cast<void*>(GetProcAddress(bridge, "bx_shader_translate_pair")));
        g_tools.release = reinterpret_cast<FreeTranslationFn>(
            reinterpret_cast<void*>(GetProcAddress(bridge, "bx_shader_free_pair_translation")));
        if (!g_tools.translate || !g_tools.release) {
            log(BX_LOG_WARN, "console_shaders",
                "bx_shader_bridge.dll has no bx_shader_translate_pair; console pipelines stay untranslated");
        }
    } else {
        log(BX_LOG_WARN, "console_shaders",
            "bx_shader_bridge.dll not found beside d3d12_xs.dll; console pipelines stay untranslated");
    }
    if (HMODULE dxc = load_beside(L"dxcompiler.dll")) {
        g_tools.dxc = reinterpret_cast<DxcCreateInstanceProc>(
            reinterpret_cast<void*>(GetProcAddress(dxc, "DxcCreateInstance")));
    }
    if (!g_tools.dxc) {
        log(BX_LOG_WARN, "console_shaders",
            "dxcompiler.dll not found beside d3d12_xs.dll; console pipelines stay untranslated");
    }
    return TRUE;
}

const Tools& tools() {
    InitOnceExecuteOnce(&g_tools_once, load_tools, nullptr, nullptr);
    return g_tools;
}

std::atomic<uint64_t> g_compiled{0};
std::atomic<uint64_t> g_from_cache{0};
std::atomic<uint64_t> g_translated{0};

uint32_t read_u32(const uint8_t* at) {
    uint32_t value;
    std::memcpy(&value, at, sizeof(value));
    return value;
}

/* The payload of the first chunk named `fourcc`, or null. Every read is bounds-checked. */
const uint8_t* find_chunk(const uint8_t* bytes, size_t len, const char* fourcc, uint32_t* size) {
    if (len < 32) return nullptr;
    const uint32_t count = read_u32(bytes + 28);
    for (uint32_t i = 0; i < count && 32 + 4 * static_cast<size_t>(i) + 4 <= len; ++i) {
        const uint32_t offset = read_u32(bytes + 32 + 4 * static_cast<size_t>(i));
        if (offset > len || len - offset < 8) continue;
        if (std::memcmp(bytes + offset, fourcc, 4) != 0) continue;
        const uint32_t chunk = read_u32(bytes + offset + 4);
        if (chunk > len - offset - 8) continue;
        if (size) *size = chunk;
        return bytes + offset + 8;
    }
    return nullptr;
}

std::mutex g_log_lock;
std::vector<std::string> g_logged_outcomes;
std::vector<uint64_t> g_logged_counts;

}  // namespace

bool console_shaders_enabled() {
    static const bool enabled = [] {
        char value[8] = {};
        const DWORD n = GetEnvironmentVariableA("BX_CONSOLE_SHADERS", value, sizeof(value));
        return n == 1 && value[0] == '1';
    }();
    return enabled;
}

const std::string& console_cache_folder() {
    static const std::string folder = [] {
        char value[MAX_PATH] = {};
        DWORD n = GetEnvironmentVariableA("BX_SHADER_CACHE", value, sizeof(value));
        std::string path;
        if (n > 0 && n < sizeof(value)) {
            path = value;
        } else {
            n = GetEnvironmentVariableA("LOCALAPPDATA", value, sizeof(value));
            if (n == 0 || n >= sizeof(value)) return std::string();
            path = std::string(value) + "\\BetterXen";
            CreateDirectoryA(path.c_str(), nullptr);
            path += "\\shader-cache";
        }
        CreateDirectoryA(path.c_str(), nullptr);
        const DWORD attributes = GetFileAttributesA(path.c_str());
        if (attributes == INVALID_FILE_ATTRIBUTES || !(attributes & FILE_ATTRIBUTE_DIRECTORY)) {
            log(BX_LOG_WARN, "console_shaders",
                "shader cache folder cannot be created; shaders are compiled every run");
            return std::string();
        }
        return path;
    }();
    return folder;
}

std::string console_cache_path(const void* source, size_t size, bool pixel) {
    if (size == 0) return std::string();
    const std::string& folder = console_cache_folder();
    if (folder.empty()) return std::string();
    char name[48];
    std::snprintf(name, sizeof(name), "\\%016llx.%s.dxil",
                  static_cast<unsigned long long>(console_fnv1a64(source, size)), pixel ? "ps" : "vs");
    return folder + name;
}

bool console_cache_read(const std::string& path, std::vector<uint8_t>& out) {
    if (path.empty()) return false;
    HANDLE file = CreateFileA(path.c_str(), GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING,
                              FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE) return false;
    LARGE_INTEGER size{};
    bool ok = GetFileSizeEx(file, &size) && size.QuadPart > 0 && size.QuadPart < (64ll << 20);
    if (ok) {
        out.resize(static_cast<size_t>(size.QuadPart));
        DWORD got = 0;
        ok = ReadFile(file, out.data(), static_cast<DWORD>(out.size()), &got, nullptr) &&
             got == out.size();
    }
    CloseHandle(file);
    return ok;
}

void console_cache_store(const std::string& path, const void* data, size_t size) {
    if (path.empty() || !data || size == 0) return;
    char temporary[MAX_PATH + 32];
    std::snprintf(temporary, sizeof(temporary), "%s.%lu.tmp", path.c_str(),
                  static_cast<unsigned long>(GetCurrentThreadId()));
    HANDLE file = CreateFileA(temporary, GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS,
                              FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE) return;
    DWORD put = 0;
    const bool ok = WriteFile(file, data, static_cast<DWORD>(size), &put, nullptr) && put == size;
    CloseHandle(file);
    if (!ok || !MoveFileExA(temporary, path.c_str(), MOVEFILE_REPLACE_EXISTING)) {
        DeleteFileA(temporary);
    }
}

uint64_t console_shaders_compiled() { return g_compiled.load(); }

uint64_t console_shaders_translated() { return g_translated.load(); }

uint64_t console_shaders_from_cache() { return g_from_cache.load(); }

namespace {

/* HLSL to DXIL (entry `main`), from the disk cache when this source was compiled before. */
bool compile(const char* source, size_t size, bool pixel, std::vector<uint8_t>& out,
             std::string& why) {
    const std::string cached = console_cache_path(source, size, pixel);
    if (console_cache_read(cached, out)) {
        ++g_from_cache;
        return true;
    }
    const Tools& t = tools();
    if (!t.dxc) {
        why = "no dxcompiler.dll";
        return false;
    }
    IDxcCompiler3* compiler = nullptr;
    HRESULT hr = t.dxc(CLSID_DxcCompiler, __uuidof(IDxcCompiler3),
                       reinterpret_cast<void**>(&compiler));
    if (FAILED(hr) || !compiler) {
        why = "DxcCreateInstance failed";
        return false;
    }
    const DxcBuffer buffer{source, size, DXC_CP_UTF8};
    LPCWSTR arguments[] = {L"-T", pixel ? L"ps_6_0" : L"vs_6_0", L"-E", L"main"};
    IDxcResult* result = nullptr;
    hr = compiler->Compile(&buffer, arguments, 4, nullptr, __uuidof(IDxcResult),
                           reinterpret_cast<void**>(&result));
    HRESULT status = hr;
    if (SUCCEEDED(hr) && result) result->GetStatus(&status);
    bool ok = false;
    if (SUCCEEDED(status) && result) {
        IDxcBlob* code = nullptr;
        if (SUCCEEDED(result->GetResult(&code)) && code && code->GetBufferSize()) {
            const auto* bytes = static_cast<const uint8_t*>(code->GetBufferPointer());
            out.assign(bytes, bytes + code->GetBufferSize());
            ok = true;
        }
        if (code) code->Release();
    }
    if (!ok) {
        why = "the compiler refused the translated source";
        IDxcBlobEncoding* errors = nullptr;
        if (result && SUCCEEDED(result->GetErrorBuffer(&errors)) && errors &&
            errors->GetBufferSize()) {
            why += ": ";
            const size_t length = errors->GetBufferSize() < 300 ? errors->GetBufferSize() : 300;
            why.append(static_cast<const char*>(errors->GetBufferPointer()), length);
        }
        if (errors) errors->Release();
    }
    if (result) result->Release();
    compiler->Release();
    if (ok) {
        ++g_compiled;
        console_cache_store(cached, out.data(), out.size());
    }
    return ok;
}

}  // namespace

bool console_translate_and_compile(const D3D12_SHADER_BYTECODE& vs,
                                   const D3D12_SHADER_BYTECODE& ps, std::vector<uint8_t>& vs_dxil,
                                   std::vector<uint8_t>& ps_dxil, std::string& reason) {
    if (!vs.pShaderBytecode || vs.BytecodeLength == 0 || !ps.pShaderBytecode ||
        ps.BytecodeLength == 0) {
        reason = "a console shader stage is empty";
        return false;
    }
    const Tools& t = tools();
    if (!t.translate || !t.release) {
        reason = "bx_shader_bridge.dll has no bx_shader_translate_pair";
        return false;
    }
    bx_shader_pair_translation_t translation{};
    const auto* vs_bytes = static_cast<const uint8_t*>(vs.pShaderBytecode);
    const auto* ps_bytes = static_cast<const uint8_t*>(ps.pShaderBytecode);
    const bx_shader_status_t status =
        t.translate(vs_bytes, vs.BytecodeLength, ps_bytes, ps.BytecodeLength, &translation);
    if (status == BX_SHADER_ERR_UNSUPPORTED) {
        reason.assign(reinterpret_cast<const char*>(translation.reason), translation.reason_len);
        if (reason.empty()) reason = "the translator refused the pair without a reason";
        t.release(&translation);
        return false;
    }
    if (status != BX_SHADER_OK) {
        reason = status == BX_SHADER_ERR_INVALID_BLOB
                     ? "an input is not console shader code"
                     : "the translator failed";
        t.release(&translation);
        return false;
    }
    ++g_translated;
    const bool vs_ok = compile(reinterpret_cast<const char*>(translation.vs_hlsl),
                                translation.vs_hlsl_len, false, vs_dxil, reason);
    const bool ps_ok =
        vs_ok && compile(reinterpret_cast<const char*>(translation.ps_hlsl),
                          translation.ps_hlsl_len, true, ps_dxil, reason);
    t.release(&translation);
    return vs_ok && ps_ok;
}

bool console_is_console_shader(const void* bytes, size_t len) {
    if (!bytes || len < 32) return false;
    const auto* at = static_cast<const uint8_t*>(bytes);
    if (std::memcmp(at, "DXBC", 4) != 0) return false;
    /* Any ACCC tag counts; only a DXIL chunk that fits counts as DXIL, so doubt refuses. */
    uint32_t size = 0;
    return find_chunk(at, len, "ACCC", &size) && !find_chunk(at, len, "DXIL", &size);
}

void console_log_once(const char* outcome, bx_log_level_t level, const char* detail) {
    std::lock_guard<std::mutex> lock(g_log_lock);
    for (size_t i = 0; i < g_logged_outcomes.size(); ++i) {
        if (g_logged_outcomes[i] != outcome) continue;
        ++g_logged_counts[i];
        return;
    }
    g_logged_outcomes.emplace_back(outcome);
    g_logged_counts.push_back(1);
    log(level, "console_shaders", "%s: %s (translated=%llu compiled=%llu cached=%llu)", outcome,
        detail, static_cast<unsigned long long>(g_translated.load()),
        static_cast<unsigned long long>(g_compiled.load()),
        static_cast<unsigned long long>(g_from_cache.load()));
}

BxCarriedWaveLanes console_wave_lanes(const D3D12_SHADER_BYTECODE& stage) {
    BxCarriedWaveLanes lanes;
    if (!stage.pShaderBytecode || stage.BytecodeLength < 32) return lanes;
    const auto* bytes = static_cast<const uint8_t*>(stage.pShaderBytecode);
    const size_t len = static_cast<size_t>(stage.BytecodeLength);
    uint32_t size = 0;
    const uint8_t* psv0 = find_chunk(bytes, len, "PSV0", &size);
    if (!psv0 || size < 4) return lanes;
    const uint32_t info_size = read_u32(psv0);
    if (info_size < 24 || size < 4u + 24u) return lanes;
    lanes.min = read_u32(psv0 + 4 + 16);
    lanes.max = read_u32(psv0 + 4 + 20);
    lanes.known = true;
    return lanes;
}

bool console_prepare_pair(D3D12_GRAPHICS_PIPELINE_STATE_DESC& desc, std::vector<uint8_t>& vs_storage,
                           std::vector<uint8_t>& ps_storage, BxCarriedWaveLanes& carried) {
    /*
     * The carried lanes are returned to the caller rather than held in a file-scope global:
     * `CreateGraphicsPipelineState` may be called from more than one thread, and a shared
     * value would let one thread's pair clobber another's before its gate reads it.
     */
    carried = BxCarriedWaveLanes{};
    if (!console_shaders_enabled()) return false;
    if (!console_is_console_shader(desc.VS.pShaderBytecode, static_cast<size_t>(desc.VS.BytecodeLength)) ||
        !console_is_console_shader(desc.PS.pShaderBytecode, static_cast<size_t>(desc.PS.BytecodeLength))) {
        return false;
    }
    // Capture the origin container's `PSV0` **before** the stage is replaced: the compiled
    // DXIL carries none, and the gate must not lose a `[WaveSize(64)]` constraint.
    // Capture **both** stages' `PSV0` lanes before the swap: a `[WaveSize(64)]`
    // constraint can live on the pixel shader alone, and carrying only the VS
    // lanes would let a PS-only wide-wave pipeline through. The wider of the
    // two is the constraint the gate must enforce.
    const BxCarriedWaveLanes vs_lanes = console_wave_lanes(desc.VS);
    const BxCarriedWaveLanes ps_lanes = console_wave_lanes(desc.PS);
    carried = vs_lanes;
    if (ps_lanes.known && (!vs_lanes.known || ps_lanes.min > vs_lanes.min)) {
        carried = ps_lanes;
    }
    std::string reason;
    if (!console_translate_and_compile(desc.VS, desc.PS, vs_storage, ps_storage, reason)) {
        console_log_once("console_pair_refused", BX_LOG_WARN, reason.c_str());
        return false;
    }
    desc.VS.pShaderBytecode = vs_storage.data();
    desc.VS.BytecodeLength = vs_storage.size();
    desc.PS.pShaderBytecode = ps_storage.data();
    desc.PS.BytecodeLength = ps_storage.size();
    console_log_once("console_pair_translated", BX_LOG_INFO,
                     "VS and PS translated and compiled to DXIL");
    return true;
}
