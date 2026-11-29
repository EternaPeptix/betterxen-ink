// Conformance test for bx_runtime_veh.dll's opt-in diagnostics (BX_VEH_AV_CONTEXT, BX_VEH_AV_ALL,
// BX_VEH_WATCH, BX_VEH_HIT, BX_VEH_SAMPLE).
//
// The switches are read when runtime_veh attaches, before main, so the parent starts this same
// executable as a child once per mode with that mode's environment, then reads the shared JSONL
// log (BX_LOG_FILE) for the records the child produced. Expected values come from what each child
// does, not from runtime_veh. Every record must be valid JSON and valid UTF-8.
//
// Run under `bx-cli run --log`. Exit 0: all checks passed. Exit 1: a check failed. Exit 77: the
// host cannot run a mode (logged as SKIP).
#include <windows.h>

#include <cctype>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <string>
#include <vector>

extern "C" __declspec(dllimport) uint64_t bx_veh_get_clwb_trap_count(void);

// A store whose length the child's handler knows (mov [rcx], rdx = 48 89 11), used to make a
// write fault the child can step over.
extern "C" void store_qword(volatile uint64_t* at, uint64_t value);
asm(".globl store_qword\n"
    "store_qword:\n"
    "    movq %rdx, (%rcx)\n"
    "    ret\n");

// The code-breakpoint target. Not inlined, so the child calls the address the parent passes.
extern "C" __attribute__((noinline)) int hit_target(const char* text) {
    volatile int sum = 0;
    for (const char* c = text; *c; ++c) sum += *c;
    return sum;
}

namespace {

int g_failures = 0;
int g_checks = 0;

void check(bool ok, const char* what) {
    ++g_checks;
    if (!ok) {
        ++g_failures;
        std::printf("FAIL: test_veh_diagnostics: %s\n", what);
    }
}

constexpr uintptr_t kWatchBase = 0x7A0000000ull;   // the child's watched allocation

// --- Child side --------------------------------------------------------------------------------

volatile LONG g_child_avs = 0;

LONG CALLBACK child_handler(PEXCEPTION_POINTERS ep) {
    if (ep->ExceptionRecord->ExceptionCode != EXCEPTION_ACCESS_VIOLATION) return EXCEPTION_CONTINUE_SEARCH;
    InterlockedIncrement(&g_child_avs);
    // A real fault in store_qword: step over its 3-byte store.
    if (reinterpret_cast<uintptr_t>(ep->ExceptionRecord->ExceptionAddress) == reinterpret_cast<uintptr_t>(&store_qword)) {
        ep->ContextRecord->Rip += 3;
    }
    return EXCEPTION_CONTINUE_EXECUTION;   // a raised (continuable) one resumes after RaiseException
}

void raise_av() {
    const ULONG_PTR info[2] = {1, 0x1234};
    RaiseException(EXCEPTION_ACCESS_VIOLATION, 0, 2, info);
}

DWORD WINAPI raise_many(LPVOID) {
    for (int i = 0; i < 8; ++i) raise_av();
    return 0;
}

int child(const char* mode, const char* arg) {
    (void)bx_veh_get_clwb_trap_count();   // keeps the runtime_veh import
    AddVectoredExceptionHandler(0, child_handler);   // after runtime_veh's own handler
    if (!std::strcmp(mode, "off")) {
        for (int i = 0; i < 4; ++i) raise_av();
        return g_child_avs == 4 ? 0 : 2;
    }
    if (!std::strcmp(mode, "av")) {
        HANDLE threads[4];
        for (auto& t : threads) t = CreateThread(nullptr, 0, raise_many, nullptr, 0, nullptr);
        WaitForMultipleObjects(4, threads, TRUE, 10000);
        for (auto t : threads) CloseHandle(t);
        return g_child_avs == 32 ? 0 : 2;
    }
    if (!std::strcmp(mode, "watch")) {
        auto* base = static_cast<uint8_t*>(VirtualAlloc(reinterpret_cast<void*>(kWatchBase), 0x10000,
                                                        MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE));
        if (base != reinterpret_cast<uint8_t*>(kWatchBase)) return 77;
        // The helper thread protects the page once it is committed.
        MEMORY_BASIC_INFORMATION mbi{};
        for (int i = 0; i < 2000; ++i) {
            if (VirtualQuery(base, &mbi, sizeof(mbi)) && mbi.Protect == PAGE_READONLY) break;
            Sleep(1);
        }
        if (mbi.Protect != PAGE_READONLY) return 3;
        *reinterpret_cast<volatile uint64_t*>(base + 0x10) = 0x1122334455667788ull;   // watched: logged
        *reinterpret_cast<volatile uint64_t*>(base + 0x200) = 7;                     // same page, not watched
        if (*reinterpret_cast<volatile uint64_t*>(base + 0x10) != 0x1122334455667788ull) return 4;
        // Decommit the watched page: the next write faults, and runtime_veh cannot unprotect the
        // page, so it must disarm and pass the fault on (to child_handler) rather than loop.
        if (!VirtualFree(base, 0x1000, MEM_DECOMMIT)) return 5;
        const LONG before = g_child_avs;
        store_qword(reinterpret_cast<volatile uint64_t*>(base + 0x10), 9);
        return g_child_avs == before + 1 ? 0 : 6;
    }
    if (!std::strcmp(mode, "hit")) {
        const uintptr_t expected = static_cast<uintptr_t>(std::strtoull(arg, nullptr, 16));
        if (expected != reinterpret_cast<uintptr_t>(&hit_target)) return 77;   // image relocated
        hit_target("quote\" back\\ path");
        hit_target("second call");
        return 0;
    }
    if (!std::strcmp(mode, "sample")) {
        const DWORD until = GetTickCount() + 300;
        volatile uint64_t spin = 0;
        while (GetTickCount() < until) spin = spin + 1;
        return spin ? 0 : 2;
    }
    return 2;
}

// --- Parent side -------------------------------------------------------------------------------

std::wstring widen(const char* s) {
    std::wstring out;
    while (*s) out.push_back(static_cast<wchar_t>(static_cast<unsigned char>(*s++)));
    return out;
}

std::string read_log_from(const char* path, uint64_t offset) {
    std::string text;
    HANDLE f = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr, OPEN_EXISTING, 0, nullptr);
    if (f == INVALID_HANDLE_VALUE) return text;
    LARGE_INTEGER at;
    at.QuadPart = static_cast<LONGLONG>(offset);
    SetFilePointerEx(f, at, nullptr, FILE_BEGIN);
    char buf[65536];
    DWORD got = 0;
    while (ReadFile(f, buf, sizeof(buf), &got, nullptr) && got) text.append(buf, got);
    CloseHandle(f);
    return text;
}

uint64_t file_size(const char* path) {
    WIN32_FILE_ATTRIBUTE_DATA data{};
    if (!GetFileAttributesExA(path, GetFileExInfoStandard, &data)) return 0;
    return (static_cast<uint64_t>(data.nFileSizeHigh) << 32) | data.nFileSizeLow;
}

// A JSONL record: one object whose strings use only JSON escapes and no raw control characters,
// in valid UTF-8.
bool valid_record(const std::string& line) {
    if (line.size() < 2 || line.front() != '{' || line.back() != '}') return false;
    bool in_string = false;
    for (size_t i = 0; i < line.size(); ++i) {
        const unsigned char c = static_cast<unsigned char>(line[i]);
        if (c >= 0x80) {   // UTF-8 sequence
            const int extra = (c & 0xE0) == 0xC0 ? 1 : (c & 0xF0) == 0xE0 ? 2 : (c & 0xF8) == 0xF0 ? 3 : -1;
            if (extra < 0 || i + extra >= line.size()) return false;
            for (int k = 1; k <= extra; ++k) {
                if ((static_cast<unsigned char>(line[i + k]) & 0xC0) != 0x80) return false;
            }
            i += extra;
            continue;
        }
        if (!in_string) {
            if (c == '"') in_string = true;
            continue;
        }
        if (c < 0x20) return false;
        if (c == '"') {
            in_string = false;
        } else if (c == '\\') {
            if (i + 1 >= line.size()) return false;
            const char e = line[++i];
            if (e == 'u') {
                if (i + 4 >= line.size()) return false;
                for (int k = 1; k <= 4; ++k) {
                    if (!std::isxdigit(static_cast<unsigned char>(line[i + k]))) return false;
                }
                i += 4;
            } else if (!std::strchr("\"\\/bfnrt", e)) {
                return false;
            }
        }
    }
    return !in_string;
}

std::vector<std::string> records(const std::string& text, const char* event) {
    std::vector<std::string> out;
    const std::string needle = std::string("\"event\":\"") + event + "\"";
    size_t start = 0;
    while (start < text.size()) {
        size_t end = text.find('\n', start);
        if (end == std::string::npos) end = text.size();
        std::string line = text.substr(start, end - start);
        if (!line.empty() && line.back() == '\r') line.pop_back();
        if (line.find(needle) != std::string::npos) out.push_back(line);
        start = end + 1;
    }
    return out;
}

struct ChildRun {
    DWORD exit_code = 0xFFFFFFFF;
    std::string log;
};

// Starts `exe` as a child in `mode` with the extra environment variables, waits for it, and
// returns its exit code and the log lines it appended.
ChildRun run_child(const std::wstring& exe, const char* mode, const char* arg,
                   const std::vector<std::wstring>& extra_env, const char* log_path) {
    ChildRun run;
    std::wstring block;
    if (wchar_t* env = GetEnvironmentStringsW()) {
        for (const wchar_t* p = env; *p; p += std::wcslen(p) + 1) {
            std::wstring entry(p);
            if (entry.rfind(L"BX_VEH_", 0) == 0) continue;   // only this mode's switches
            block += entry;
            block.push_back(L'\0');
        }
        FreeEnvironmentStringsW(env);
    }
    for (const auto& e : extra_env) {
        block += e;
        block.push_back(L'\0');
    }
    block.push_back(L'\0');
    std::wstring cmd = L"\"" + exe + L"\" child " + widen(mode) + L" " + widen(arg);
    STARTUPINFOW si{};
    si.cb = sizeof(si);
    PROCESS_INFORMATION pi{};
    const uint64_t before = file_size(log_path);
    if (!CreateProcessW(exe.c_str(), cmd.data(), nullptr, nullptr, FALSE, CREATE_UNICODE_ENVIRONMENT, block.data(),
                        nullptr, &si, &pi)) {
        return run;
    }
    if (WaitForSingleObject(pi.hProcess, 60000) == WAIT_OBJECT_0) GetExitCodeProcess(pi.hProcess, &run.exit_code);
    else TerminateProcess(pi.hProcess, 9);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    run.log = read_log_from(log_path, before);
    return run;
}

bool all_valid(const std::vector<std::string>& lines) {
    for (const auto& l : lines) {
        if (!valid_record(l)) {
            std::printf("  invalid record: %.200s\n", l.c_str());
            return false;
        }
    }
    return true;
}

int parent(const char* log_path) {
    wchar_t self[MAX_PATH];
    GetModuleFileNameW(nullptr, self, MAX_PATH);
    const std::wstring exe(self);
    int skipped = 0;

    // Off: synthetic access violations produce no av_context record.
    {
        ChildRun r = run_child(exe, "off", "-", {}, log_path);
        check(r.exit_code == 0, "off: child handled its access violations (exit 0)");
        check(records(r.log, "av_context").empty(), "off: no av_context record without BX_VEH_AV_CONTEXT");
    }

    // AV context from four threads at once, with a spec containing a quote, a backslash and a
    // control character and far too long for one line: 16 records (the cap), each valid JSON.
    std::wstring spec = L"BX_VEH_AV_CONTEXT=zz\"q\\b\x01,";
    for (int i = 0; i < 80; ++i) spec += L"*10+8,";
    {
        ChildRun r = run_child(exe, "av", "-", {spec, L"BX_VEH_AV_ALL=1"}, log_path);
        const auto lines = records(r.log, "av_context");
        check(r.exit_code == 0, "av: every access violation reached the child (exit 0)");
        check(lines.size() == 16, "av: 16 av_context records from 32 faults (the cap)");
        check(all_valid(lines), "av: every av_context record is valid JSON");
        bool escaped = false;
        for (const auto& l : lines) escaped = escaped || l.find("zz\\\"q\\\\b\\u0001") != std::string::npos;
        check(escaped, "av: the spec token is JSON-escaped");
        bool stack = true;
        for (const auto& l : lines) stack = stack && l.find("| stack:") != std::string::npos;
        check(stack, "av: a truncated spec still leaves room for the stack");
    }

    // A non-ASCII module name in the stack must stay valid UTF-8.
    {
        std::wstring dir = exe.substr(0, exe.find_last_of(L'\\') + 1);
        const std::wstring copy = dir + L"veh_ünïcode.exe";
        if (CopyFileW(exe.c_str(), copy.c_str(), FALSE)) {
            ChildRun r = run_child(copy, "av", "-", {L"BX_VEH_AV_CONTEXT=1", L"BX_VEH_AV_ALL=1"}, log_path);
            const auto lines = records(r.log, "av_context");
            check(r.exit_code == 0 && !lines.empty(), "unicode: the renamed child logged av_context");
            check(all_valid(lines), "unicode: records with a non-ASCII module name are valid JSON and UTF-8");
            bool named = false;
            for (const auto& l : lines) named = named || l.find("veh_\xc3\xbc" "n\xc3\xaf" "code") != std::string::npos;
            check(named, "unicode: the module name is written in UTF-8");
            DeleteFileW(copy.c_str());
        } else {
            std::printf("SKIP: unicode mode: could not copy the executable\n");
            ++skipped;
        }
    }

    // Write watch: one logged write, a write outside the range not logged, and a protection
    // failure that disarms the watch and lets the fault reach the guest.
    {
        wchar_t watch[64];
        std::swprintf(watch, 64, L"BX_VEH_WATCH=%llx:8", static_cast<unsigned long long>(kWatchBase + 0x10));
        ChildRun r = run_child(exe, "watch", "-", {watch}, log_path);
        if (r.exit_code == 77) {
            std::printf("SKIP: watch mode: the fixed test address is not free in this process\n");
            ++skipped;
        } else {
            const auto writes = records(r.log, "watched_write");
            const auto disarmed = records(r.log, "diagnostic_disarmed");
            check(r.exit_code == 0, "watch: the write to the decommitted page reached the child (exit 0)");
            check(writes.size() == 1 && writes[0].find("address=7a0000010") != std::string::npos &&
                      writes[0].find("value_after=1122334455667788") != std::string::npos,
                  "watch: exactly the watched write is logged, with its value");
            check(disarmed.size() == 1 && disarmed[0].find("watch: could not unprotect") != std::string::npos,
                  "watch: a failed protection change disarms the watch and is logged");
            check(all_valid(writes) && all_valid(disarmed), "watch: records are valid JSON");
        }
    }

    // Code breakpoint: two calls, two hits (the breakpoint is re-armed), the string argument safe.
    {
        char address[32];
        std::snprintf(address, sizeof(address), "%llx", static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(&hit_target)));
        std::wstring hit = L"BX_VEH_HIT=" + widen(address);
        ChildRun r = run_child(exe, "hit", address, {hit}, log_path);
        if (r.exit_code == 77) {
            std::printf("SKIP: hit mode: the child's image was relocated\n");
            ++skipped;
        } else {
            const auto hits = records(r.log, "code_hit");
            check(r.exit_code == 0, "hit: the child ran through both breakpoint hits (exit 0)");
            check(hits.size() == 2, "hit: both calls are logged (the breakpoint is re-armed)");
            check(all_valid(hits), "hit: code_hit records are valid JSON");
            bool text = false;
            for (const auto& l : hits) text = text || l.find("[rcx]s=quote_ back_ path") != std::string::npos;
            check(text, "hit: a string argument is logged with quote and backslash made safe");
        }
    }

    // Sampler: records while the child runs, valid JSON, and a clean exit.
    {
        ChildRun r = run_child(exe, "sample", "-", {L"BX_VEH_SAMPLE=5"}, log_path);
        const auto samples = records(r.log, "sample");
        check(r.exit_code == 0, "sample: the child exits normally with the sampler running");
        check(!samples.empty(), "sample: sample records are written");
        check(all_valid(samples), "sample: sample records are valid JSON");
    }

    if (g_failures) {
        std::printf("FAIL: test_veh_diagnostics (%d of %d checks failed)\n", g_failures, g_checks);
        return 1;
    }
    if (skipped) {
        std::printf("SKIP: test_veh_diagnostics: %d mode(s) could not run on this host (%d checks passed)\n", skipped, g_checks);
        return 77;
    }
    std::printf("PASS: test_veh_diagnostics (%d checks: off, AV context, UTF-8 module names, write watch, code hit, sampler)\n",
                g_checks);
    return 0;
}

}  // namespace

int main(int argc, char** argv) {
    if (argc >= 4 && !std::strcmp(argv[1], "child")) return child(argv[2], argv[3]);
    char log_path[MAX_PATH];
    const DWORD n = GetEnvironmentVariableA("BX_LOG_FILE", log_path, sizeof(log_path));
    if (n == 0 || n >= sizeof(log_path)) {
        std::printf("FAIL: test_veh_diagnostics: BX_LOG_FILE must be set (run under bx-cli run --log)\n");
        return 1;
    }
    return parent(log_path);
}
