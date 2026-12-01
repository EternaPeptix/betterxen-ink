#include <windows.h>
#include <tlhelp32.h>
#include <atomic>
#include <cstdio>
#include <cstdarg>
#include <cstdlib>
#include <cstring>
#include <cwchar>
#include <initializer_list>
#include <intrin.h>

#include "bx_config.h"
#include "bx_log.h"

namespace {

CRITICAL_SECTION g_log_lock;
bool g_log_lock_ready = false;
HANDLE g_log_handle = INVALID_HANDLE_VALUE;
PVOID g_veh_handle = nullptr;
LPTOP_LEVEL_EXCEPTION_FILTER g_previous_filter = nullptr;
std::atomic_flag g_crash_logged{};
std::atomic<bool> g_crash_in_flight{false};
std::atomic<uint64_t> g_clwb_traps{0};
std::atomic<uint32_t> g_breakpoint_records{0};

// Breakpoint and assertion-failure records per process, so a guest that uses int3 on purpose
// cannot flood the log.
constexpr uint32_t kMaxBreakpointRecords = 16;
constexpr DWORD kStatusAssertionFailure = 0xC0000420;

// Other AMD-only instructions Rosetta 2 (and Intel CPUs) raise #UD on. Their
// counts reach the JSONL trace only: the frozen .def has no export for them.
enum AmdKind { kClzero, kMonitorx, kMwaitx, kRdpru, kExtrq, kInsertq, kAmdKinds };
constexpr const char* kAmdEvents[kAmdKinds] = {
    "clzero_trapped", "monitorx_trapped", "mwaitx_trapped",
    "rdpru_trapped", "extrq_trapped", "insertq_trapped"};
std::atomic<uint64_t> g_amd_traps[kAmdKinds]{};
bx_runtime_config_t g_config = {
    BX_ABI_VERSION,
    BX_PROFILE_LOCKHART,
    /* Routine INFO chatter (pso_shader, create, call) is opt-in: it costs a
     * critical section and a WriteFile per record, on the PSO-creation path.
     * Warnings and errors stay on by default. Set BX_LOG_LEVEL=info to see it. */
    BX_LOG_WARN,
    8ULL * 1024ULL * 1024ULL * 1024ULL, /* Default 8 GiB Lockhart title budget */
    0u,
    1u,
    1u,
    0u
};

void write_log_line(const char* line, size_t len) {
    // Pause regular logging while a terminal crash record is being emitted so
    // background threads cannot interleave with the unlocked crash WriteFile.
    if (g_crash_in_flight.load(std::memory_order_acquire)) {
        return;
    }
    if (g_log_lock_ready) {
        EnterCriticalSection(&g_log_lock);
    }
    if (g_log_handle != INVALID_HANDLE_VALUE) {
        DWORD written = 0;
        WriteFile(g_log_handle, line, static_cast<DWORD>(len), &written, nullptr);
    } else {
        DWORD written = 0;
        HANDLE err = GetStdHandle(STD_ERROR_HANDLE);
        if (err && err != INVALID_HANDLE_VALUE) {
            WriteFile(err, line, static_cast<DWORD>(len), &written, nullptr);
        }
    }
    /*
     * `OutputDebugStringA` raises a kernel-mode exception that a debugger catches; with none attached
     * the OS still takes the trip. Sampling once keeps the mirror for an attached debugger without
     * paying for it per line. A debugger attached later misses the lines written before it, which
     * the file log covers anyway.
     */
    static const bool debugger_attached = IsDebuggerPresent() != FALSE;
    if (debugger_attached) {
        OutputDebugStringA(line);
    }
    if (g_log_lock_ready) {
        LeaveCriticalSection(&g_log_lock);
    }
}

constexpr size_t kMaxInstructionLength = 15;

size_t read_instruction(uint64_t rip, uint8_t (&bytes)[kMaxInstructionLength]) {
    HANDLE process = GetCurrentProcess();
    if (ReadProcessMemory(process, reinterpret_cast<LPCVOID>(rip),
                          bytes, sizeof(bytes), nullptr)) {
        return sizeof(bytes);
    }

    // A short instruction can end immediately before an inaccessible page.
    size_t size = 0;
    while (size < sizeof(bytes) &&
           ReadProcessMemory(process, reinterpret_cast<LPCVOID>(rip + size),
                             &bytes[size], 1, nullptr)) {
        ++size;
    }
    return size;
}

// CLWB is 66 0F AE /6 with a memory operand. The address-size override
// selects 32-bit addressing but leaves the ModRM/SIB displacement lengths intact.
size_t decode_clwb_length(const uint8_t* ip, size_t size) {
    size_t idx = 0;
    bool has_66 = false;
    while (idx < size) {
        const uint8_t byte = ip[idx];
        if (byte == 0x66) {
            has_66 = true;
        } else if (byte != 0x67 && byte != 0x26 && byte != 0x2E &&
                   byte != 0x36 && byte != 0x3E && byte != 0x64 && byte != 0x65) {
            break;
        }
        ++idx;
    }

    // x86-64 allows at most one REX prefix immediately before the opcode.
    if (idx < size && (ip[idx] & 0xF0) == 0x40) {
        ++idx;
    }
    if (!has_66 || size - idx < 3 || ip[idx] != 0x0F || ip[idx + 1] != 0xAE) {
        return 0;
    }
    idx += 2;

    const uint8_t modrm = ip[idx++];
    const uint8_t mod = modrm >> 6;
    const uint8_t reg = (modrm >> 3) & 7;
    const uint8_t rm = modrm & 7;
    if (mod == 3 || reg != 6) {
        return 0;
    }

    uint8_t base = rm;
    if (rm == 4) {
        if (idx == size) {
            return 0;
        }
        base = ip[idx++] & 7;
    }
    if (mod == 1) {
        idx += 1;
    } else if (mod == 2 || (mod == 0 && base == 5)) {
        idx += 4;
    }
    return idx <= size ? idx : 0;
}

bool is_adx_opcode(const uint8_t* ip, size_t size) {
    size_t idx = 0;
    while (idx < size && (ip[idx] == 0x66 || ip[idx] == 0xF3)) {
        ++idx;
    }
    if (idx == 0) {
        return false;
    }
    if (idx < size && (ip[idx] & 0xF0) == 0x40) {
        ++idx;
    }
    // Require the 3-byte ADCX/ADOX opcode (0F 38 F6) plus at least 1 ModRM byte.
    return size - idx >= 4 && ip[idx] == 0x0F && ip[idx + 1] == 0x38 && ip[idx + 2] == 0xF6;
}

// Logs the first trap of a kind and then every power of two, as for clwb.
void log_sampled_trap(const char* event, uint64_t count, uint64_t rip, size_t len) {
    if (count == 1 || (count & (count - 1)) == 0) {
        char msg[160];
        std::snprintf(msg, sizeof(msg),
                      "rip=0x%016llx len=%zu total_traps=%llu",
                      static_cast<unsigned long long>(rip), len,
                      static_cast<unsigned long long>(count));
        /*
         * WARN, not INFO: a trapped guest instruction is a real compatibility
         * event, and the default level is WARN. The record is already sampled
         * (first hit, then powers of two), so it is not a hot-path cost.
         */
        bx_log_emit(BX_LOG_WARN, "runtime_veh", event, msg);
    }
}

// The instruction encodings and architectural effects below are derived from
// AMD APM vol. 3 (24594, rev. 3.36), Instruction Prefixes and CLZERO, MONITORX,
// MWAITX, RDPRU, and vol. 4 (26568, rev. 3.25), EXTRQ and INSERTQ.
struct AmdInstruction {
    AmdKind kind = kAmdKinds;
    size_t length = 0;
    bool address32 = false;
    size_t destination = 0;
    size_t source = 0;
    bool immediate = false;
    uint16_t field = 0;
};

AmdInstruction decode_amd_instruction(const uint8_t* bytes, size_t size) {
    if (size < 3) {
        return {};
    }

    const bool address32 = bytes[0] == 0x67;
    const bool extract = bytes[0] == 0x66;
    const bool insert = bytes[0] == 0xF2;
    size_t offset = (address32 || extract || insert) ? 1 : 0;
    uint8_t rex = 0;
    if ((bytes[offset] & 0xF0) == 0x40) {
        rex = bytes[offset++];
    }
    if (size - offset < 3 || bytes[offset] != 0x0F) {
        return {};
    }

    const uint8_t opcode = bytes[offset + 1];
    const uint8_t operand = bytes[offset + 2];
    const size_t length = offset + 3;
    if (!extract && !insert && opcode == 0x01) {
        switch (operand) {
        case 0xFC: return {kClzero, length, address32};
        case 0xFA: return {kMonitorx, length, address32};
        case 0xFB: return address32 ? AmdInstruction{} : AmdInstruction{kMwaitx, length};
        case 0xFD: return address32 ? AmdInstruction{} : AmdInstruction{kRdpru, length};
        default: return {};
        }
    }

    if ((!extract && !insert) || (opcode != 0x78 && opcode != 0x79) ||
        (operand & 0xC0) != 0xC0) {
        return {};
    }
    const bool immediate = opcode == 0x78;
    const unsigned reg = (operand & 0x38) >> 3;
    if (immediate && (size - length < 2 || (extract && reg != 0))) {
        return {};
    }

    const size_t rm = (operand & 7) + ((rex & 1) ? 8 : 0);
    AmdInstruction result{extract ? kExtrq : kInsertq, length};
    result.destination = extract && immediate ? rm : reg + ((rex & 4) ? 8 : 0);
    result.source = rm;
    result.immediate = immediate;
    if (immediate) {
        result.length += 2;
        result.field = static_cast<uint16_t>(bytes[length + 1] * 256u + bytes[length]);
    }
    return result;
}

void apply_sse4a(const AmdInstruction& instruction, CONTEXT& context) {
    M128A* registers = context.FltSave.XmmRegisters;
    M128A& destination = registers[instruction.destination];
    const M128A source = registers[instruction.source];
    const bool extract = instruction.kind == kExtrq;

    // EXTRQ takes register controls from bits 13:0 and INSERTQ from 77:64.
    uint64_t field = instruction.field;
    if (!instruction.immediate) {
        field = extract ? source.Low : static_cast<uint64_t>(source.High);
    }
    const unsigned index = (field & 0x3F00) >> 8;
    const unsigned width = field & 0x3F;
    const uint64_t low_mask = width ? UINT64_MAX >> (64 - width) : UINT64_MAX;
    if (extract) {
        destination.Low = (destination.Low >> index) & low_mask;
    } else {
        const uint64_t positioned_mask = low_mask << index;
        destination.Low = (destination.Low & ~positioned_mask) |
                          ((source.Low << index) & positioned_mask);
    }
    // The APM leaves the upper quadword and out-of-range fields undefined.
}

bool zero_guest_cache_line(uint64_t address, EXCEPTION_RECORD& exception) {
    // The supported guest has 64-byte cache lines. An aligned line fits
    // in one Windows page, including when the address is at the end of it.
    constexpr uintptr_t line_size = 64;
    const uintptr_t start = address & ~(line_size - 1);
    constexpr DWORD write_protections = PAGE_READWRITE | PAGE_WRITECOPY |
                                       PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    MEMORY_BASIC_INFORMATION page{};
    if (VirtualQuery(reinterpret_cast<const void*>(start), &page, sizeof(page)) &&
        page.State == MEM_COMMIT && (page.Protect & write_protections) &&
        !(page.Protect & PAGE_GUARD)) {
        std::memset(reinterpret_cast<void*>(start), 0, line_size);
        return true;
    }

    // Pass the write fault on at the original guest RIP. Guard pages use
    // the same fallback, without Windows' one-shot guard-page semantics.
    exception.ExceptionCode = EXCEPTION_ACCESS_VIOLATION;
    exception.NumberParameters = 2;
    exception.ExceptionInformation[0] = 1; // Write access.
    exception.ExceptionInformation[1] = start;
    return false;
}

bool apply_amd_instruction(const AmdInstruction& instruction, CONTEXT& context,
                           EXCEPTION_RECORD& exception) {
    switch (instruction.kind) {
    case kClzero:
        return zero_guest_cache_line(instruction.address32 ? static_cast<uint32_t>(context.Rax)
                                                           : context.Rax, exception);
    case kMonitorx:
        // There is no host monitor state. MWAITX may complete immediately.
        return true;
    case kMwaitx:
        // Approximate an early wakeup with one scheduler yield.
        SwitchToThread();
        return true;
    case kRdpru: {
        const uint32_t selector = static_cast<uint32_t>(context.Rcx);
        const uint64_t counter = selector < 2 ? __rdtsc() : 0;
        context.Rax = static_cast<uint32_t>(counter);
        context.Rdx = static_cast<uint32_t>(counter >> 32);

        // The APM specifies zero for these five flags and marks CF modified.
        // BetterXen chooses a clear CF until its native behavior is verified.
        constexpr DWORD arithmetic_flags = (1u << 11) | (1u << 7) | (1u << 6) |
                                           (1u << 4) | (1u << 2) | (1u << 0);
        context.EFlags &= ~arithmetic_flags;
        return true;
    }
    case kExtrq:
    case kInsertq:
        apply_sse4a(instruction, context);
        return true;
    case kAmdKinds:
        return false;
    }
    return false;
}

LONG WINAPI log_unhandled_exception(PEXCEPTION_POINTERS ep) {
    // Wine can invoke the top-level filter again for the same terminal fault.
    if (ep && ep->ExceptionRecord && ep->ContextRecord &&
        !g_crash_logged.test_and_set(std::memory_order_relaxed)) {
        g_crash_in_flight.store(true, std::memory_order_release);
        const CONTEXT& ctx = *ep->ContextRecord;
        MEMORY_BASIC_INFORMATION region{};
        unsigned long long module_base = 0;
        if (VirtualQuery(reinterpret_cast<LPCVOID>(ctx.Rip), &region, sizeof(region)) &&
            region.Type == MEM_IMAGE) {
            module_base = reinterpret_cast<uintptr_t>(region.AllocationBase);
        }

        char line[1024];
        int length = std::snprintf(
            line, sizeof(line),
            "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"ERROR\",\"sub\":\"runtime_veh\","
            "\"event\":\"unhandled_exception\",\"exception_code\":\"0x%08lx\","
            "\"module_base\":\"0x%016llx\",\"rva\":\"0x%016llx\","
            "\"rip\":\"0x%016llx\",\"rsp\":\"0x%016llx\","
            "\"registers\":{\"rax\":\"0x%016llx\",\"rbx\":\"0x%016llx\","
            "\"rcx\":\"0x%016llx\",\"rdx\":\"0x%016llx\",\"rsi\":\"0x%016llx\","
            "\"rdi\":\"0x%016llx\",\"rbp\":\"0x%016llx\",\"r8\":\"0x%016llx\","
            "\"r9\":\"0x%016llx\",\"r10\":\"0x%016llx\",\"r11\":\"0x%016llx\","
            "\"r12\":\"0x%016llx\",\"r13\":\"0x%016llx\",\"r14\":\"0x%016llx\","
            "\"r15\":\"0x%016llx\"}}\n",
            static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
            ep->ExceptionRecord->ExceptionCode, module_base,
            module_base ? ctx.Rip - module_base : 0ULL, ctx.Rip, ctx.Rsp,
            ctx.Rax, ctx.Rbx, ctx.Rcx, ctx.Rdx, ctx.Rsi, ctx.Rdi, ctx.Rbp,
            ctx.R8, ctx.R9, ctx.R10, ctx.R11, ctx.R12, ctx.R13, ctx.R14, ctx.R15);
        // A crashed thread may already own the regular logger's lock.
        HANDLE output = g_log_handle != INVALID_HANDLE_VALUE
            ? g_log_handle : GetStdHandle(STD_ERROR_HANDLE);
        if (length > 0 && length < static_cast<int>(sizeof(line)) &&
            output && output != INVALID_HANDLE_VALUE) {
            DWORD written = 0;
            WriteFile(output, line, static_cast<DWORD>(length), &written, nullptr);
        }
    }

    const LONG disposition = g_previous_filter ? g_previous_filter(ep) : EXCEPTION_CONTINUE_SEARCH;
    if (disposition == EXCEPTION_CONTINUE_EXECUTION) {
        g_crash_in_flight.store(false, std::memory_order_release);
        g_crash_logged.clear(std::memory_order_relaxed);
    }
    return disposition;
}

// A guest with its own crash reporter replaces the top-level filter installed at attach, so
// log_unhandled_exception never sees its assertions. The vectored handler runs before the
// guest's top-level filter and before any vectored handler the guest registers last; a handler
// the guest registers first can resume the exception before this one sees it. It records
// breakpoints and assertion failures with their module offset. They are first-chance, so the
// guest may still handle them; handling is left unchanged.
void log_breakpoint(const EXCEPTION_RECORD& record) {
    // Past the cap the counter is not advanced again, so it cannot wrap around to 1.
    if (g_breakpoint_records.load(std::memory_order_relaxed) >= kMaxBreakpointRecords) {
        return;
    }
    const uint32_t index = g_breakpoint_records.fetch_add(1, std::memory_order_relaxed) + 1;
    if (index > kMaxBreakpointRecords) {
        return;
    }
    // The calls below can change the thread's last-error value; a resumed first-chance exception
    // must leave the guest's error state as it was.
    const DWORD last_error = GetLastError();
    const uintptr_t address = reinterpret_cast<uintptr_t>(record.ExceptionAddress);
    MEMORY_BASIC_INFORMATION region{};
    uintptr_t module_base = 0;
    char module[MAX_PATH] = "?";
    if (VirtualQuery(record.ExceptionAddress, &region, sizeof(region)) &&
        region.Type == MEM_IMAGE) {
        module_base = reinterpret_cast<uintptr_t>(region.AllocationBase);
        // Wide API plus an explicit UTF-8 conversion: the ANSI form returns the name in the
        // active code page, which would make a non-ASCII module name invalid UTF-8 in the JSON.
        wchar_t path[MAX_PATH];
        const DWORD length =
            GetModuleFileNameW(reinterpret_cast<HMODULE>(module_base), path, MAX_PATH);
        if (length > 0 && length < MAX_PATH) {
            const wchar_t* slash = std::wcsrchr(path, L'\\');
            const wchar_t* name = slash ? slash + 1 : path;
            if (WideCharToMultiByte(CP_UTF8, 0, name, -1, module, sizeof(module), nullptr, nullptr) == 0) {
                std::snprintf(module, sizeof(module), "?");
            }
        }
    }

    char line[1024];
    const int length = std::snprintf(
        line, sizeof(line),
        "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"WARN\",\"sub\":\"runtime_veh\","
        "\"event\":\"breakpoint_exception\",\"exception_code\":\"0x%08lx\","
        "\"module\":\"%s\",\"module_base\":\"0x%016llx\",\"rva\":\"0x%016llx\","
        "\"address\":\"0x%016llx\",\"record\":%u,\"limit\":%u}\n",
        static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
        record.ExceptionCode, module, static_cast<unsigned long long>(module_base),
        static_cast<unsigned long long>(module_base ? address - module_base : 0),
        static_cast<unsigned long long>(address), index, kMaxBreakpointRecords);
    if (length > 0 && length < static_cast<int>(sizeof(line))) {
        write_log_line(line, static_cast<size_t>(length));
    }
    SetLastError(last_error);
}

// Diagnostics (off unless BX_VEH_AV_CONTEXT is set): the first access violations in an image
// are logged with the general registers and, for each address in the variable, 64 bytes of
// memory. An entry "*ADDR+OFF" first reads the pointer at ADDR, then dumps at pointer + OFF.
// Reads are guarded by VirtualQuery; handling is left unchanged (first chance, search continues).
bool readable_bytes(uintptr_t address, size_t size) {
    MEMORY_BASIC_INFORMATION region{};
    if (!VirtualQuery(reinterpret_cast<void*>(address), &region, sizeof(region)) || region.State != MEM_COMMIT ||
        (region.Protect & (PAGE_NOACCESS | PAGE_GUARD))) {
        return false;
    }
    return address + size <= reinterpret_cast<uintptr_t>(region.BaseAddress) + region.RegionSize;
}

// A JSONL line built with bounded appends: an append that does not fit is dropped and marks the
// line truncated, so the length never passes the buffer. Four bytes stay reserved for the closing
// "\"}\n". Text from the environment or module names goes through add_escaped.
class LineBuf {
public:
    LineBuf(char* p, size_t cap) : p_(p), cap_(cap - 4) { p_[0] = '\0'; }
    void add(const char* fmt, ...) {
        if (truncated_) return;
        va_list ap;
        va_start(ap, fmt);
        const int n = std::vsnprintf(p_ + len_, cap_ - len_, fmt, ap);
        va_end(ap);
        if (n < 0 || static_cast<size_t>(n) >= cap_ - len_) {
            p_[len_] = '\0';   // drop the partial append
            truncated_ = true;
            return;
        }
        len_ += static_cast<size_t>(n);
    }
    // JSON string escaping for " \ and control characters; other bytes (UTF-8) pass through.
    void add_escaped(const char* text, size_t max) {
        for (size_t i = 0; text[i] && i < max && !truncated_; ++i) {
            const unsigned char ch = static_cast<unsigned char>(text[i]);
            if (ch == '"' || ch == '\\') add("\\%c", ch);
            else if (ch < 0x20) add("\\u%04x", ch);
            else add("%c", ch);
        }
    }
    bool room(size_t n) const { return !truncated_ && cap_ - len_ > n; }
    // Closes the JSON string and object and writes the line.
    void finish() {
        std::memcpy(p_ + len_, "\"}\n", 4);
        write_log_line(p_, len_ + 3);
    }

private:
    char* p_;
    size_t cap_;
    size_t len_ = 0;
    bool truncated_ = false;
};

// A module's file name (without the directory) in UTF-8, or "?" when it cannot be read.
void module_name_utf8(uintptr_t base, char* out, size_t size) {
    wchar_t path[MAX_PATH];
    const DWORD n = base ? GetModuleFileNameW(reinterpret_cast<HMODULE>(base), path, MAX_PATH) : 0;
    if (n == 0 || n >= MAX_PATH) {
        std::snprintf(out, size, "?");
        return;
    }
    const wchar_t* slash = std::wcsrchr(path, L'\\');
    const wchar_t* name = slash ? slash + 1 : path;
    if (WideCharToMultiByte(CP_UTF8, 0, name, -1, out, static_cast<int>(size), nullptr, nullptr) == 0) {
        std::snprintf(out, size, "?");
    }
}

// BX_VEH_AV_CONTEXT and BX_VEH_AV_ALL, read once when runtime_veh attaches. With the context
// switch unset the access-violation path does nothing at all.
char g_av_spec[512];
bool g_av_context_on = false;
bool g_av_all = false;

void read_av_switches() {
    const DWORD n = GetEnvironmentVariableA("BX_VEH_AV_CONTEXT", g_av_spec, sizeof(g_av_spec));
    g_av_context_on = n > 0 && n < sizeof(g_av_spec);
    char v[4];
    const DWORD k = GetEnvironmentVariableA("BX_VEH_AV_ALL", v, sizeof(v));
    g_av_all = k > 0 && k < sizeof(v) && v[0] == '1';
}

void log_av_context(const EXCEPTION_POINTERS& ep) {
    static std::atomic<uint32_t> logged{0};
    if (!g_av_context_on || logged.fetch_add(1) >= 16) return;
    const CONTEXT& c = *ep.ContextRecord;
    char line[1600];
    LineBuf out(line, sizeof(line));
    out.add("{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"WARN\",\"sub\":\"runtime_veh\",\"event\":\"av_context\","
            "\"detail\":\"rip=%llx fault=%llx rax=%llx rbx=%llx rcx=%llx rdx=%llx rsi=%llx rdi=%llx rbp=%llx "
            "rsp=%llx r8=%llx r9=%llx r10=%llx r11=%llx r12=%llx r13=%llx r14=%llx r15=%llx",
            static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
            (unsigned long long)c.Rip,
            (unsigned long long)(ep.ExceptionRecord->NumberParameters >= 2 ? ep.ExceptionRecord->ExceptionInformation[1] : 0),
            (unsigned long long)c.Rax, (unsigned long long)c.Rbx, (unsigned long long)c.Rcx,
            (unsigned long long)c.Rdx, (unsigned long long)c.Rsi, (unsigned long long)c.Rdi,
            (unsigned long long)c.Rbp, (unsigned long long)c.Rsp, (unsigned long long)c.R8,
            (unsigned long long)c.R9, (unsigned long long)c.R10, (unsigned long long)c.R11,
            (unsigned long long)c.R12, (unsigned long long)c.R13, (unsigned long long)c.R14,
            (unsigned long long)c.R15);
    // The comma-separated spec, scanned without shared state (several threads can fault at once).
    for (const char* cursor = g_av_spec; *cursor && out.room(220);) {
        const char* comma = std::strchr(cursor, ',');
        const size_t length = comma ? static_cast<size_t>(comma - cursor) : std::strlen(cursor);
        char item[64];
        const size_t take = length < sizeof(item) - 1 ? length : sizeof(item) - 1;
        std::memcpy(item, cursor, take);
        item[take] = '\0';
        cursor += length + (comma ? 1 : 0);
        // "*A+O": dump at [A]+O.  "**A+O1+O2": dump at [[A]+O1]+O2.
        const int derefs = item[0] == '*' ? (item[1] == '*' ? 2 : 1) : 0;
        char* rest = nullptr;
        uintptr_t address = static_cast<uintptr_t>(std::strtoull(item + derefs, &rest, 16));
        uintptr_t offsets[2] = {0, 0};
        for (int k = 0; k < 2 && rest && *rest == '+'; ++k) offsets[k] = static_cast<uintptr_t>(std::strtoull(rest + 1, &rest, 16));
        bool ok = true;
        for (int k = 0; k < derefs && ok; ++k) {
            ok = readable_bytes(address, 8);
            if (ok) address = *reinterpret_cast<const uintptr_t*>(address) + offsets[k];
        }
        out.add(" | ");
        out.add_escaped(item, sizeof(item));
        if (!ok) {
            out.add(" unresolved");
            continue;
        }
        if (derefs == 0) address += offsets[0];
        out.add(" @%llx:", (unsigned long long)address);
        MEMORY_BASIC_INFORMATION mbi{};
        if (VirtualQuery(reinterpret_cast<void*>(address), &mbi, sizeof(mbi))) {
            out.add(" [type=%lx prot=%lx alloc=%llx region=%llx+%llx]", static_cast<unsigned long>(mbi.Type),
                    static_cast<unsigned long>(mbi.Protect), (unsigned long long)reinterpret_cast<uintptr_t>(mbi.AllocationBase),
                    (unsigned long long)reinterpret_cast<uintptr_t>(mbi.BaseAddress), (unsigned long long)mbi.RegionSize);
        }
        if (!readable_bytes(address, 64)) {
            out.add(" unreadable");
            continue;
        }
        const auto* q = reinterpret_cast<const uint64_t*>(address);
        for (int i = 0; i < 8; ++i) out.add(" %llx", (unsigned long long)q[i]);
    }
    // The faulting thread's stack: up to eight frames, unwound from its context, as module+offset.
    out.add(" | stack:");
    CONTEXT walk = c;
    for (int i = 0; i < 8 && walk.Rip && out.room(64); ++i) {
        MEMORY_BASIC_INFORMATION region{};
        uintptr_t base = 0;
        if (VirtualQuery(reinterpret_cast<void*>(walk.Rip), &region, sizeof(region)) && region.Type == MEM_IMAGE) {
            base = reinterpret_cast<uintptr_t>(region.AllocationBase);
        }
        char name[96] = "anon";
        if (base) module_name_utf8(base, name, sizeof(name));
        out.add(" ");
        out.add_escaped(name, 24);
        out.add("+%llx", (unsigned long long)(walk.Rip - base));
        DWORD64 image = 0;
        PRUNTIME_FUNCTION fn = RtlLookupFunctionEntry(walk.Rip, &image, nullptr);
        if (!fn) {
            if (!readable_bytes(static_cast<uintptr_t>(walk.Rsp), 8)) break;
            walk.Rip = *reinterpret_cast<const DWORD64*>(walk.Rsp);
            walk.Rsp += 8;
            continue;
        }
        PVOID handler_data = nullptr;
        DWORD64 frame = 0;
        RtlVirtualUnwind(UNW_FLAG_NHANDLER, image, walk.Rip, fn, &walk, &handler_data, &frame, nullptr);
    }
    out.finish();
}

// A diagnostic that had to stop (a protection change failed): logged once per kind.
void log_disarmed(const char* what, uintptr_t address) {
    char line[256];
    const int len = std::snprintf(line, sizeof(line),
                                  "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"WARN\",\"sub\":\"runtime_veh\",\"event\":\"diagnostic_disarmed\","
                                  "\"detail\":\"%s address=%llx error=%lu\"}\n",
                                  static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(), what,
                                  (unsigned long long)address, GetLastError());
    if (len > 0 && len < static_cast<int>(sizeof(line))) write_log_line(line, static_cast<size_t>(len));
}

// Set when runtime_veh detaches: helper threads stop at their next step and log nothing more.
std::atomic<bool> g_diag_stop{false};
std::atomic<int> g_diag_threads{0};

// Diagnostics (off unless BX_VEH_WATCH=ADDR:LEN, hex): a software write watch. A helper thread
// makes the page holding [ADDR, ADDR+LEN) read-only as soon as that page is committed. Each
// write fault in the page is allowed by restoring write access and single-stepping the writing
// instruction; writes inside the range are logged with the instruction's module offset and the
// value after the write, then the page is protected again. Writes by other threads while the
// page is briefly writable are not seen, and system calls that write into the page fail while
// it is protected, so this is for diagnosis only.
uintptr_t g_watch_begin = 0, g_watch_end = 0, g_watch_page = 0;
std::atomic<bool> g_watch_armed{false};
std::atomic<uint32_t> g_watch_logged{0};
DWORD g_watch_tls = TLS_OUT_OF_INDEXES;

// The watched address: "A:LEN", or a pointer chain "*A+O:LEN" / "**A+O1+O2:LEN" that the helper
// thread resolves once every pointer in it is non-null and readable.
uintptr_t g_watch_root = 0, g_watch_offsets[2] = {0, 0}, g_watch_length = 8;
int g_watch_derefs = 0;

bool resolve_watch(uintptr_t* out) {
    uintptr_t address = g_watch_root;
    for (int k = 0; k < g_watch_derefs; ++k) {
        if (!readable_bytes(address, 8)) return false;
        const uintptr_t next = *reinterpret_cast<const uintptr_t*>(address);
        if (!next) return false;
        address = next + g_watch_offsets[k];
    }
    if (g_watch_derefs == 0) address += g_watch_offsets[0];
    *out = address;
    return true;
}

DWORD WINAPI watch_arm_thread(LPVOID) {
    for (int i = 0; i < 600000 && !g_watch_armed.load() && !g_diag_stop.load(); ++i) {
        uintptr_t begin = 0;
        DWORD old = 0;
        if (resolve_watch(&begin) && readable_bytes(begin, g_watch_length)) {
            g_watch_begin = begin;
            g_watch_end = begin + g_watch_length;
            g_watch_page = begin & ~static_cast<uintptr_t>(4095);
            char line[512];
            int len = std::snprintf(line, sizeof(line),
                                    "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"watch_armed\","
                                    "\"detail\":\"address=%llx contents:",
                                    static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
                                    (unsigned long long)begin);
            for (uintptr_t a = begin; a + 8 <= g_watch_end && len < static_cast<int>(sizeof(line)) - 24; a += 8) {
                len += std::snprintf(line + len, sizeof(line) - len, " %llx",
                                     (unsigned long long)*reinterpret_cast<const uint64_t*>(a));
            }
            len += std::snprintf(line + len, sizeof(line) - len, "\"}\n");
            if (len > 0 && len < static_cast<int>(sizeof(line))) write_log_line(line, static_cast<size_t>(len));
            if (VirtualProtect(reinterpret_cast<void*>(g_watch_page), 4096, PAGE_READONLY, &old)) {
                g_watch_armed = true;
            } else {
                log_disarmed("watch: could not protect the page", g_watch_page);
            }
            break;
        }
        Sleep(1);
    }
    return 0;
}

void start_write_watch() {
    char spec[96];
    const DWORD n = GetEnvironmentVariableA("BX_VEH_WATCH", spec, sizeof(spec));
    if (n == 0 || n >= sizeof(spec)) return;
    g_watch_derefs = spec[0] == '*' ? (spec[1] == '*' ? 2 : 1) : 0;
    char* rest = nullptr;
    g_watch_root = static_cast<uintptr_t>(std::strtoull(spec + g_watch_derefs, &rest, 16));
    for (int k = 0; k < 2 && rest && *rest == '+'; ++k) g_watch_offsets[k] = static_cast<uintptr_t>(std::strtoull(rest + 1, &rest, 16));
    if (rest && *rest == ':') g_watch_length = static_cast<uintptr_t>(std::strtoull(rest + 1, nullptr, 16));
    g_watch_tls = TlsAlloc();
    if (g_watch_tls == TLS_OUT_OF_INDEXES) return;
    if (HANDLE t = CreateThread(nullptr, 0, watch_arm_thread, nullptr, 0, nullptr)) {
        ++g_diag_threads;
        CloseHandle(t);
    }
}

void log_watched_write(uintptr_t rip, uintptr_t address, uint64_t value) {
    if (g_watch_logged.fetch_add(1) >= 64) return;
    MEMORY_BASIC_INFORMATION region{};
    uintptr_t base = 0;
    if (VirtualQuery(reinterpret_cast<void*>(rip), &region, sizeof(region)) && region.Type == MEM_IMAGE) {
        base = reinterpret_cast<uintptr_t>(region.AllocationBase);
    }
    char line[256];
    const int len = std::snprintf(line, sizeof(line),
                                  "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"watched_write\","
                                  "\"detail\":\"rip=%llx module_base=%llx address=%llx value_after=%llx\"}\n",
                                  static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
                                  (unsigned long long)rip, (unsigned long long)base, (unsigned long long)address,
                                  (unsigned long long)value);
    if (len > 0 && len < static_cast<int>(sizeof(line))) write_log_line(line, static_cast<size_t>(len));
}

// Returns true when the exception belonged to the write watch and was handled.
bool handle_write_watch(PEXCEPTION_POINTERS ep) {
    if (!g_watch_armed.load() || g_watch_tls == TLS_OUT_OF_INDEXES) return false;
    const EXCEPTION_RECORD& r = *ep->ExceptionRecord;
    if (r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && r.NumberParameters >= 2 && r.ExceptionInformation[0] == 1) {
        const uintptr_t address = static_cast<uintptr_t>(r.ExceptionInformation[1]);
        if ((address & ~static_cast<uintptr_t>(4095)) != g_watch_page) return false;
        DWORD old = 0;
        if (!VirtualProtect(reinterpret_cast<void*>(g_watch_page), 4096, PAGE_READWRITE, &old)) {
            // Fail open: the write cannot be allowed, so the guest gets its access violation.
            g_watch_armed = false;
            log_disarmed("watch: could not unprotect the page", g_watch_page);
            return false;
        }
        // Remember the write for the single-step that follows it (+1 so 0 means "none").
        TlsSetValue(g_watch_tls, reinterpret_cast<void*>(address + 1));
        ep->ContextRecord->EFlags |= 0x100;
        return true;
    }
    if (r.ExceptionCode == EXCEPTION_SINGLE_STEP) {
        const uintptr_t pending = reinterpret_cast<uintptr_t>(TlsGetValue(g_watch_tls));
        if (!pending) return false;
        TlsSetValue(g_watch_tls, nullptr);
        const uintptr_t address = pending - 1;
        if (address >= g_watch_begin && address < g_watch_end) {
            const uintptr_t slot = address & ~static_cast<uintptr_t>(7);
            log_watched_write(static_cast<uintptr_t>(reinterpret_cast<uintptr_t>(r.ExceptionAddress)), address,
                              *reinterpret_cast<const uint64_t*>(slot));
        }
        DWORD old = 0;
        if (!g_watch_armed.load() || !VirtualProtect(reinterpret_cast<void*>(g_watch_page), 4096, PAGE_READONLY, &old)) {
            if (g_watch_armed.exchange(false)) log_disarmed("watch: could not re-protect the page", g_watch_page);
        }
        return true;
    }
    return false;
}

// Diagnostics (off unless BX_VEH_WATCH_RANGE=A:LEN, hex, at most 16 MiB): a write watch over a
// range of pages, for data whose exact address moves between runs. A helper thread makes each
// read-write page in the range read-only as soon as it is committed. A write fault is allowed by
// restoring the page and single-stepping the instruction; the write is logged with its address,
// the value after it and up to six frames of the writing thread, unwound from its context. After
// 64 logged writes the whole range is made writable again and the watch stops.
constexpr size_t kRangeWatchPages = 4096;
uintptr_t g_rw_begin = 0, g_rw_end = 0;
std::atomic<uint8_t> g_rw_armed[kRangeWatchPages];
std::atomic<bool> g_rw_on{false};
std::atomic<uint32_t> g_rw_logged{0};
DWORD g_rw_tls = TLS_OUT_OF_INDEXES;

void range_watch_stop() {
    g_rw_on = false;
    for (size_t i = 0; i < kRangeWatchPages; ++i) {
        if (g_rw_armed[i].exchange(0)) {
            DWORD old = 0;
            VirtualProtect(reinterpret_cast<void*>(g_rw_begin + i * 4096), 4096, PAGE_READWRITE, &old);
        }
    }
}

// "*A+O:LEN": the range starts at [A] + O, resolved once the pointer at A is readable and non-zero.
uintptr_t g_rw_root = 0, g_rw_offset = 0, g_rw_length = 0;

DWORD WINAPI range_watch_thread(LPVOID) {
    if (g_rw_root) {
        for (int i = 0; i < 600000; ++i) {
            if (g_diag_stop.load()) return 0;
            if (readable_bytes(g_rw_root, 8) && *reinterpret_cast<const uintptr_t*>(g_rw_root)) break;
            Sleep(1);
        }
        if (!readable_bytes(g_rw_root, 8) || !*reinterpret_cast<const uintptr_t*>(g_rw_root)) return 0;
        const uintptr_t begin = (*reinterpret_cast<const uintptr_t*>(g_rw_root) + g_rw_offset) & ~static_cast<uintptr_t>(4095);
        g_rw_end = (begin + g_rw_length + 4095) & ~static_cast<uintptr_t>(4095);
        g_rw_begin = begin;
        char line[200];
        const int len = std::snprintf(line, sizeof(line),
                                      "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"range_watch_resolved\","
                                      "\"detail\":\"begin=%llx end=%llx\"}\n",
                                      static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
                                      (unsigned long long)g_rw_begin, (unsigned long long)g_rw_end);
        if (len > 0 && len < static_cast<int>(sizeof(line))) write_log_line(line, static_cast<size_t>(len));
    }
    const size_t pages = (g_rw_end - g_rw_begin) / 4096;
    for (int round = 0; round < 600000 && g_rw_on.load() && !g_diag_stop.load(); ++round) {
        bool all = true;
        for (size_t i = 0; i < pages && g_rw_on.load(); ++i) {
            if (g_rw_armed[i].load()) continue;
            all = false;
            const uintptr_t page = g_rw_begin + i * 4096;
            MEMORY_BASIC_INFORMATION region{};
            if (!VirtualQuery(reinterpret_cast<void*>(page), &region, sizeof(region)) || region.State != MEM_COMMIT ||
                region.Protect != PAGE_READWRITE) {
                continue;
            }
            DWORD old = 0;
            if (VirtualProtect(reinterpret_cast<void*>(page), 4096, PAGE_READONLY, &old)) g_rw_armed[i] = 1;
        }
        if (all) break;
        Sleep(1);
    }
    return 0;
}

void start_range_watch() {
    char spec[64];
    const DWORD n = GetEnvironmentVariableA("BX_VEH_WATCH_RANGE", spec, sizeof(spec));
    if (n == 0 || n >= sizeof(spec)) return;
    char* rest = nullptr;
    const bool chain = spec[0] == '*';
    const uintptr_t first = static_cast<uintptr_t>(std::strtoull(spec + (chain ? 1 : 0), &rest, 16));
    uintptr_t offset = 0;
    if (chain && rest && *rest == '+') offset = static_cast<uintptr_t>(std::strtoull(rest + 1, &rest, 16));
    const uintptr_t length = rest && *rest == ':' ? static_cast<uintptr_t>(std::strtoull(rest + 1, nullptr, 16)) : 0;
    if (!first || !length || length > kRangeWatchPages * 4096) return;
    g_rw_tls = TlsAlloc();
    if (g_rw_tls == TLS_OUT_OF_INDEXES) return;
    if (chain) {
        g_rw_root = first;
        g_rw_offset = offset;
        g_rw_length = length;
    } else {
        g_rw_begin = first & ~static_cast<uintptr_t>(4095);
        g_rw_end = (g_rw_begin + length + 4095) & ~static_cast<uintptr_t>(4095);
    }
    g_rw_on = true;
    if (HANDLE t = CreateThread(nullptr, 0, range_watch_thread, nullptr, 0, nullptr)) {
        ++g_diag_threads;
        CloseHandle(t);
    }
}

void log_range_write(const CONTEXT& c, uintptr_t address) {
    uintptr_t frames[6]{};
    int count = 0;
    CONTEXT walk = c;
    for (; count < 6 && walk.Rip; ++count) {
        frames[count] = static_cast<uintptr_t>(walk.Rip);
        DWORD64 image = 0;
        PRUNTIME_FUNCTION fn = RtlLookupFunctionEntry(walk.Rip, &image, nullptr);
        if (!fn) {
            if (!readable_bytes(static_cast<uintptr_t>(walk.Rsp), 8)) { ++count; break; }
            walk.Rip = *reinterpret_cast<const DWORD64*>(walk.Rsp);
            walk.Rsp += 8;
            continue;
        }
        PVOID handler_data = nullptr;
        DWORD64 frame = 0;
        RtlVirtualUnwind(UNW_FLAG_NHANDLER, image, walk.Rip, fn, &walk, &handler_data, &frame, nullptr);
    }
    char line[640];
    int len = std::snprintf(line, sizeof(line),
                            "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"range_write\","
                            "\"detail\":\"address=%llx value_after=%llx frames:",
                            static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(),
                            (unsigned long long)address,
                            (unsigned long long)*reinterpret_cast<const uint64_t*>(address & ~static_cast<uintptr_t>(7)));
    for (int i = 0; i < count && len < static_cast<int>(sizeof(line)) - 48; ++i) {
        MEMORY_BASIC_INFORMATION region{};
        uintptr_t base = 0;
        if (VirtualQuery(reinterpret_cast<void*>(frames[i]), &region, sizeof(region)) && region.Type == MEM_IMAGE) {
            base = reinterpret_cast<uintptr_t>(region.AllocationBase);
        }
        len += std::snprintf(line + len, sizeof(line) - len, " %llx+%llx", (unsigned long long)base,
                             (unsigned long long)(frames[i] - base));
    }
    if (len > 0 && len < static_cast<int>(sizeof(line)) - 4) {
        len += std::snprintf(line + len, sizeof(line) - len, "\"}\n");
        write_log_line(line, static_cast<size_t>(len));
    }
}

// Returns true when the exception belonged to the range watch and was handled.
bool handle_range_watch(PEXCEPTION_POINTERS ep) {
    if (g_rw_tls == TLS_OUT_OF_INDEXES) return false;
    const EXCEPTION_RECORD& r = *ep->ExceptionRecord;
    if (r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && r.NumberParameters >= 2 && r.ExceptionInformation[0] == 1) {
        const uintptr_t address = static_cast<uintptr_t>(r.ExceptionInformation[1]);
        if (address < g_rw_begin || address >= g_rw_end) return false;
        const size_t index = (address - g_rw_begin) / 4096;
        if (!g_rw_armed[index].load()) return false;
        DWORD old = 0;
        if (!VirtualProtect(reinterpret_cast<void*>(g_rw_begin + index * 4096), 4096, PAGE_READWRITE, &old)) {
            g_rw_armed[index] = 0;   // fail open: the guest gets its access violation
            log_disarmed("range watch: could not unprotect a page", g_rw_begin + index * 4096);
            return false;
        }
        TlsSetValue(g_rw_tls, reinterpret_cast<void*>(address + 1));
        ep->ContextRecord->EFlags |= 0x100;
        return true;
    }
    if (r.ExceptionCode == EXCEPTION_SINGLE_STEP) {
        const uintptr_t pending = reinterpret_cast<uintptr_t>(TlsGetValue(g_rw_tls));
        if (!pending) return false;
        TlsSetValue(g_rw_tls, nullptr);
        const uintptr_t address = pending - 1;
        static const uint32_t cap = [] {
            char v[16];
            const DWORD k = GetEnvironmentVariableA("BX_VEH_WATCH_RANGE_MAX", v, sizeof(v));
            const unsigned long want = (k > 0 && k < sizeof(v)) ? std::strtoul(v, nullptr, 10) : 64;
            return static_cast<uint32_t>(want == 0 ? 64 : (want > 200000 ? 200000 : want));
        }();
        const uint32_t n = g_rw_logged.fetch_add(1);
        if (n < cap) log_range_write(*ep->ContextRecord, address);
        if (n + 1 >= cap) {
            range_watch_stop();
        } else if (g_rw_on.load()) {
            DWORD old = 0;
            const size_t index = (address - g_rw_begin) / 4096;
            if (g_rw_armed[index].load() &&
                !VirtualProtect(reinterpret_cast<void*>(g_rw_begin + index * 4096), 4096, PAGE_READONLY, &old)) {
                g_rw_armed[index] = 0;
                log_disarmed("range watch: could not re-protect a page", g_rw_begin + index * 4096);
            }
        }
        return true;
    }
    return false;
}

// Diagnostics (off unless BX_VEH_HIT=A1,A2,..., hex, at most 8): software code breakpoints in this
// process. Each address gets an int3 when runtime_veh attaches; a hit logs the registers, puts the
// original byte back, single-steps that instruction and re-inserts the int3. The first 16 hits per
// address are logged, then every 256th. Other threads can pass an address unseen while its byte is
// restored, so this is for diagnosis only.
struct CodeHit {
    uintptr_t address;
    uint8_t original;
    std::atomic<uint32_t> hits;
};
CodeHit g_code_hits[8];
int g_code_hit_count = 0;
DWORD g_code_hit_tls = TLS_OUT_OF_INDEXES;

// False when the byte could not be written. A failure to restore the page's original protection
// is logged: the page then stays writable, which the log record makes visible.
bool write_code_byte(uintptr_t address, uint8_t value) {
    DWORD old = 0;
    if (!VirtualProtect(reinterpret_cast<void*>(address), 1, PAGE_EXECUTE_READWRITE, &old)) return false;
    *reinterpret_cast<volatile uint8_t*>(address) = value;
    DWORD unused = 0;
    if (!VirtualProtect(reinterpret_cast<void*>(address), 1, old, &unused)) {
        log_disarmed("code hit: could not restore the page protection", address);
    }
    FlushInstructionCache(GetCurrentProcess(), reinterpret_cast<void*>(address), 1);
    return true;
}

// Diagnostics (off unless BX_VEH_SAMPLE=MS, decimal): a sampling profiler for every thread in the
// process. Every MS milliseconds a helper thread visits each other thread: while it is suspended
// only its context and up to 64 KiB of its stack are copied (no heap or loader calls, so a thread
// suspended inside either cannot deadlock the sampler). After it resumes, up to eight frames are
// unwound against the copy with the images' unwind data and logged as module base + offset, with
// the thread id. At most 20000 samples are logged. For diagnosis only.
DWORD g_sample_interval = 0;
DWORD g_sample_self = 0;
alignas(16) uint8_t g_sample_stack[64 * 1024];

void sample_thread(DWORD tid) {
    HANDLE h = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, FALSE, tid);
    if (!h) return;
    CONTEXT c{};
    c.ContextFlags = CONTEXT_FULL;
    uintptr_t stack_lo = 0;
    size_t copied = 0;
    bool got = false;
    if (SuspendThread(h) != static_cast<DWORD>(-1)) {
        got = GetThreadContext(h, &c) != FALSE;
        MEMORY_BASIC_INFORMATION region{};
        if (got && VirtualQuery(reinterpret_cast<void*>(c.Rsp), &region, sizeof(region)) && region.State == MEM_COMMIT) {
            stack_lo = static_cast<uintptr_t>(c.Rsp);
            const uintptr_t end = reinterpret_cast<uintptr_t>(region.BaseAddress) + region.RegionSize;
            copied = end - stack_lo < sizeof(g_sample_stack) ? end - stack_lo : sizeof(g_sample_stack);
            std::memcpy(g_sample_stack, reinterpret_cast<const void*>(stack_lo), copied);
        }
        ResumeThread(h);
    }
    CloseHandle(h);
    if (!got) return;
    // Unwind against the copy: stack addresses (rsp, and rbp when it points into the stack) are
    // rebased into g_sample_stack; return addresses read from it are the thread's real ones.
    const uintptr_t copy = reinterpret_cast<uintptr_t>(g_sample_stack);
    auto in_stack = [&](DWORD64 a) { return a >= stack_lo && a < stack_lo + copied; };
    CONTEXT walk = c;
    walk.Rsp = copy;
    if (in_stack(c.Rbp)) walk.Rbp = copy + (c.Rbp - stack_lo);
    uintptr_t frames[8]{};
    int count = 0;
    for (; count < 8 && walk.Rip; ++count) {
        frames[count] = static_cast<uintptr_t>(walk.Rip);
        if (walk.Rsp < copy || walk.Rsp + 8 > copy + copied) { ++count; break; }
        DWORD64 image = 0;
        PRUNTIME_FUNCTION fn = RtlLookupFunctionEntry(walk.Rip, &image, nullptr);
        if (!fn) {   // leaf function: the return address is at rsp
            walk.Rip = *reinterpret_cast<const DWORD64*>(walk.Rsp);
            walk.Rsp += 8;
            continue;
        }
        PVOID handler_data = nullptr;
        DWORD64 frame = 0;
        RtlVirtualUnwind(UNW_FLAG_NHANDLER, image, walk.Rip, fn, &walk, &handler_data, &frame, nullptr);
    }
    char line[760];
    LineBuf out(line, sizeof(line));
    out.add("{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"sample\",\"detail\":\"thread=%lu",
            static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(), tid);
    for (int i = 0; i < count && out.room(64); ++i) {
        MEMORY_BASIC_INFORMATION region{};
        uintptr_t base = 0;
        if (VirtualQuery(reinterpret_cast<void*>(frames[i]), &region, sizeof(region)) && region.Type == MEM_IMAGE) {
            base = reinterpret_cast<uintptr_t>(region.AllocationBase);
        }
        // The thread runs again, so the loader lock taken by GetModuleFileNameW cannot be held by it.
        char name[96] = "anon";
        if (base) module_name_utf8(base, name, sizeof(name));
        out.add(" ");
        out.add_escaped(name, 24);
        out.add("+%llx", (unsigned long long)(frames[i] - base));
    }
    if (!g_diag_stop.load()) out.finish();
}

DWORD WINAPI sampler_main(LPVOID) {
    const DWORD pid = GetCurrentProcessId();
    for (int logged = 0; logged < 20000 && !g_diag_stop.load();) {
        Sleep(g_sample_interval);
        if (g_diag_stop.load()) break;
        DWORD tids[256];
        int n = 0;
        HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if (snap == INVALID_HANDLE_VALUE) continue;
        THREADENTRY32 te{};
        te.dwSize = sizeof(te);
        for (BOOL ok = Thread32First(snap, &te); ok && n < 256; ok = Thread32Next(snap, &te)) {
            if (te.th32OwnerProcessID == pid && te.th32ThreadID != g_sample_self) tids[n++] = te.th32ThreadID;
        }
        CloseHandle(snap);
        for (int i = 0; i < n; ++i, ++logged) sample_thread(tids[i]);
    }
    return 0;
}

void start_sampler() {
    char spec[16];
    const DWORD n = GetEnvironmentVariableA("BX_VEH_SAMPLE", spec, sizeof(spec));
    if (n == 0 || n >= sizeof(spec)) return;
    g_sample_interval = static_cast<DWORD>(std::strtoul(spec, nullptr, 10));
    if (g_sample_interval == 0) return;
    if (HANDLE t = CreateThread(nullptr, 0, sampler_main, nullptr, 0, &g_sample_self)) {
        ++g_diag_threads;
        CloseHandle(t);
    }
}

void start_code_hits() {
    char spec[256];
    const DWORD n = GetEnvironmentVariableA("BX_VEH_HIT", spec, sizeof(spec));
    if (n == 0 || n >= sizeof(spec)) return;
    g_code_hit_tls = TlsAlloc();
    if (g_code_hit_tls == TLS_OUT_OF_INDEXES) return;
    for (const char* item = spec; *item && g_code_hit_count < 8;) {
        char* end = nullptr;
        const uintptr_t address = static_cast<uintptr_t>(std::strtoull(item, &end, 16));
        const char* comma = std::strchr(item, ',');
        item = comma ? comma + 1 : item + std::strlen(item);
        MEMORY_BASIC_INFORMATION region{};
        if (!address || !VirtualQuery(reinterpret_cast<void*>(address), &region, sizeof(region)) ||
            region.Type != MEM_IMAGE || region.State != MEM_COMMIT) {
            continue;
        }
        CodeHit& hit = g_code_hits[g_code_hit_count];
        hit.address = address;
        hit.original = *reinterpret_cast<const uint8_t*>(address);
        if (write_code_byte(address, 0xCC)) ++g_code_hit_count;
    }
    char line[160];
    const int len = std::snprintf(line, sizeof(line),
                                  "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"code_hits_armed\","
                                  "\"detail\":\"count=%d\"}\n",
                                  static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(), g_code_hit_count);
    if (len > 0 && len < static_cast<int>(sizeof(line))) write_log_line(line, static_cast<size_t>(len));
}

void log_code_hit(const CodeHit& hit, uint32_t count, const CONTEXT& c) {
    char line[2048];
    int len = std::snprintf(
        line, sizeof(line),
        "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"INFO\",\"sub\":\"runtime_veh\",\"event\":\"code_hit\","
        "\"detail\":\"address=%llx hit=%u rax=%llx rbx=%llx rcx=%llx rdx=%llx rsi=%llx rdi=%llx rbp=%llx rsp=%llx "
        "r8=%llx r9=%llx r10=%llx r11=%llx r12=%llx r13=%llx r14=%llx r15=%llx",
        static_cast<unsigned long long>(GetTickCount64()), GetCurrentThreadId(), (unsigned long long)hit.address, count,
        (unsigned long long)c.Rax, (unsigned long long)c.Rbx, (unsigned long long)c.Rcx, (unsigned long long)c.Rdx,
        (unsigned long long)c.Rsi, (unsigned long long)c.Rdi, (unsigned long long)c.Rbp, (unsigned long long)c.Rsp,
        (unsigned long long)c.R8, (unsigned long long)c.R9, (unsigned long long)c.R10, (unsigned long long)c.R11,
        (unsigned long long)c.R12, (unsigned long long)c.R13, (unsigned long long)c.R14, (unsigned long long)c.R15);
    // The first 16 bytes behind the three argument registers, when they point at readable memory.
    const struct {
        const char* name;
        DWORD64 value;
    } args[] = {{"rcx", c.Rcx}, {"rdx", c.Rdx}, {"r8", c.R8}};
    for (const auto& a : args) {
        if (len <= 0 || len >= static_cast<int>(sizeof(line)) - 64 || !readable_bytes(static_cast<uintptr_t>(a.value), 16)) continue;
        const auto* q = reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(a.value));
        len += std::snprintf(line + len, sizeof(line) - len, " [%s]=%016llx %016llx", a.name, (unsigned long long)q[0],
                             (unsigned long long)q[1]);
        // Printable text (a path or name argument): up to 96 characters of it.
        const auto* s = reinterpret_cast<const unsigned char*>(static_cast<uintptr_t>(a.value));
        if (s[0] >= 0x20 && s[0] < 0x7f && s[1] >= 0x20 && s[1] < 0x7f && readable_bytes(static_cast<uintptr_t>(a.value), 96)) {
            char text[97];
            int n = 0;
            while (n < 96 && s[n] >= 0x20 && s[n] < 0x7f) {
                text[n] = (s[n] == '"' || s[n] == '\\') ? '_' : static_cast<char>(s[n]);
                ++n;
            }
            text[n] = '\0';
            if (len < static_cast<int>(sizeof(line)) - 120) {
                len += std::snprintf(line + len, sizeof(line) - len, " [%s]s=%s", a.name, text);
            }
        }
    }
    // BX_VEH_HIT_RDX=LEN (hex, at most 0x200): also dump LEN bytes of the object rdx points to.
    static const size_t rdx_len = [] {
        char v[16];
        const DWORD n = GetEnvironmentVariableA("BX_VEH_HIT_RDX", v, sizeof(v));
        if (n == 0 || n >= sizeof(v)) return static_cast<size_t>(0);
        const size_t want = static_cast<size_t>(std::strtoull(v, nullptr, 16)) & ~static_cast<size_t>(7);
        return want > 0x200 ? static_cast<size_t>(0x200) : want;
    }();
    if (rdx_len && len > 0 && readable_bytes(static_cast<uintptr_t>(c.Rdx), rdx_len)) {
        const auto* q = reinterpret_cast<const uint64_t*>(static_cast<uintptr_t>(c.Rdx));
        len += std::snprintf(line + len, sizeof(line) - len, " rdx_obj:");
        for (size_t i = 0; i < rdx_len / 8 && len < static_cast<int>(sizeof(line)) - 24; ++i) {
            len += std::snprintf(line + len, sizeof(line) - len, " %llx", (unsigned long long)q[i]);
        }
    }
    if (len > 0 && len < static_cast<int>(sizeof(line)) - 4) {
        len += std::snprintf(line + len, sizeof(line) - len, "\"}\n");
        write_log_line(line, static_cast<size_t>(len));
    }
}

// Returns true when the exception belonged to a code breakpoint and was handled.
bool handle_code_hit(PEXCEPTION_POINTERS ep) {
    if (g_code_hit_count == 0) return false;
    const EXCEPTION_RECORD& r = *ep->ExceptionRecord;
    CONTEXT& c = *ep->ContextRecord;
    if (r.ExceptionCode == EXCEPTION_BREAKPOINT) {
        const uintptr_t at = reinterpret_cast<uintptr_t>(r.ExceptionAddress);
        for (int i = 0; i < g_code_hit_count; ++i) {
            CodeHit& hit = g_code_hits[i];
            if (at != hit.address && c.Rip - 1 != hit.address) continue;
            const uint32_t count = hit.hits.fetch_add(1) + 1;
            static const bool every = [] {
                char v[4];
                const DWORD n = GetEnvironmentVariableA("BX_VEH_HIT_ALL", v, sizeof(v));
                return n > 0 && n < sizeof(v) && v[0] == '1';
            }();
            if (count <= 16 || count % 256 == 0 || (every && count <= 20000)) log_code_hit(hit, count, c);
            if (!write_code_byte(hit.address, hit.original)) {
                // The original instruction cannot be put back: stop handling this address and let
                // the breakpoint reach the guest instead of looping on it.
                log_disarmed("code hit: could not restore the original byte", hit.address);
                hit.address = 0;
                return false;
            }
            c.Rip = hit.address;
            c.EFlags |= 0x100;
            TlsSetValue(g_code_hit_tls, reinterpret_cast<void*>(static_cast<uintptr_t>(i + 1)));
            return true;
        }
        return false;
    }
    if (r.ExceptionCode == EXCEPTION_SINGLE_STEP) {
        const uintptr_t pending = reinterpret_cast<uintptr_t>(TlsGetValue(g_code_hit_tls));
        if (!pending) return false;
        TlsSetValue(g_code_hit_tls, nullptr);
        CodeHit& hit = g_code_hits[pending - 1];
        if (hit.address && !g_diag_stop.load() && !write_code_byte(hit.address, 0xCC)) {
            log_disarmed("code hit: could not re-insert the breakpoint", hit.address);
            hit.address = 0;
        }
        return true;
    }
    return false;
}

// Restores every page and code byte the diagnostics changed (used at detach).
void disarm_diagnostics() {
    if (g_watch_armed.exchange(false)) {
        DWORD old = 0;
        VirtualProtect(reinterpret_cast<void*>(g_watch_page), 4096, PAGE_READWRITE, &old);
    }
    if (g_rw_on.load() || g_rw_begin) range_watch_stop();
    for (int i = 0; i < g_code_hit_count; ++i) {
        CodeHit& hit = g_code_hits[i];
        if (hit.address && *reinterpret_cast<const volatile uint8_t*>(hit.address) == 0xCC) {
            write_code_byte(hit.address, hit.original);
        }
        hit.address = 0;
    }
    for (DWORD* tls : {&g_watch_tls, &g_rw_tls, &g_code_hit_tls}) {
        if (*tls != TLS_OUT_OF_INDEXES) {
            TlsFree(*tls);
            *tls = TLS_OUT_OF_INDEXES;
        }
    }
}

/* Diagnostic (off unless BX_CONTINUE_ASSERTS=1): a title's continuable assert is an int3 in its
   own executable followed by code that carries on when no debugger is attached to take it. With
   the switch, such an int3 in the main executable is stepped over instead of reaching the title's
   crash reporter. Each address is logged once (assert_continued), so the run report still lists
   every assert that fired. An int3 anywhere else (BetterXen, system or other modules) is left as
   it was. */
static bool continue_assert(PEXCEPTION_POINTERS ep) {
    // Reading the switch and querying memory must not change the faulting thread's last-error
    // value, which the title may read after it continues (test_veh_breakpoint checks it).
    struct KeepLastError {
        DWORD saved = GetLastError();
        ~KeepLastError() { SetLastError(saved); }
    } keep_last_error;
    static const bool enabled = [] {
        char v[4] = {};
        const DWORD n = GetEnvironmentVariableA("BX_CONTINUE_ASSERTS", v, sizeof(v));
        return n == 1 && v[0] == '1';
    }();
    if (!enabled) return false;
    const auto at = reinterpret_cast<uintptr_t>(ep->ExceptionRecord->ExceptionAddress);
    const auto exe = reinterpret_cast<uintptr_t>(GetModuleHandleW(nullptr));
    MEMORY_BASIC_INFORMATION region{};
    if (!VirtualQuery(reinterpret_cast<void*>(at), &region, sizeof(region)) ||
        reinterpret_cast<uintptr_t>(region.AllocationBase) != exe || *reinterpret_cast<const uint8_t*>(at) != 0xCC) {
        return false;
    }
    static std::atomic<uintptr_t> seen[256];
    bool first = true;
    for (auto& slot : seen) {
        uintptr_t value = slot.load();
        if (value == at) {
            first = false;
            break;
        }
        if (value == 0 && slot.compare_exchange_strong(value, at)) break;
        if (value == at) {
            first = false;
            break;
        }
    }
    if (first) {
        char detail[96];
        std::snprintf(detail, sizeof(detail), "title assert at rva 0x%llx stepped over",
                      static_cast<unsigned long long>(at - exe));
        bx_log_emit(BX_LOG_WARN, "runtime_veh", "assert_continued", detail);
    }
    ep->ContextRecord->Rip = at + 1;
    return true;
}

LONG CALLBACK bx_veh_handler(PEXCEPTION_POINTERS ep) {
    if (!ep || !ep->ExceptionRecord || !ep->ContextRecord) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if (handle_code_hit(ep)) return EXCEPTION_CONTINUE_EXECUTION;
    if (handle_range_watch(ep)) return EXCEPTION_CONTINUE_EXECUTION;
    if (handle_write_watch(ep)) return EXCEPTION_CONTINUE_EXECUTION;
    const DWORD code = ep->ExceptionRecord->ExceptionCode;
    if (code == EXCEPTION_BREAKPOINT || code == kStatusAssertionFailure) {
        log_breakpoint(*ep->ExceptionRecord);
        if (code == EXCEPTION_BREAKPOINT && continue_assert(ep)) return EXCEPTION_CONTINUE_EXECUTION;
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if (code == EXCEPTION_ACCESS_VIOLATION) {
        if (!g_av_context_on) return EXCEPTION_CONTINUE_SEARCH;   // diagnostics off: no work at all
        MEMORY_BASIC_INFORMATION region{};
        if (g_av_all || (VirtualQuery(ep->ExceptionRecord->ExceptionAddress, &region, sizeof(region)) && region.Type == MEM_IMAGE)) {
            log_av_context(*ep);
        }
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if (code != EXCEPTION_ILLEGAL_INSTRUCTION) {
        return EXCEPTION_CONTINUE_SEARCH;
    }

    uint8_t ip[kMaxInstructionLength]{};
    const size_t size = read_instruction(ep->ContextRecord->Rip, ip);
    if (g_config.enable_clwb_veh) {
        size_t len = decode_clwb_length(ip, size);
        if (len > 0) {
            uint64_t count = g_clwb_traps.fetch_add(1, std::memory_order_relaxed) + 1;
            log_sampled_trap("clwb_trapped", count, ep->ContextRecord->Rip, len);
            ep->ContextRecord->Rip += len;
            return EXCEPTION_CONTINUE_EXECUTION;
        }
    }

    const AmdInstruction instruction = decode_amd_instruction(ip, size);
    if (instruction.length != 0) {
        if (!apply_amd_instruction(instruction, *ep->ContextRecord, *ep->ExceptionRecord)) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        const uint64_t count =
            g_amd_traps[instruction.kind].fetch_add(1, std::memory_order_relaxed) + 1;
        log_sampled_trap(kAmdEvents[instruction.kind], count, ep->ContextRecord->Rip,
                         instruction.length);
        ep->ContextRecord->Rip += instruction.length;
        return EXCEPTION_CONTINUE_EXECUTION;
    }

    if (g_config.enable_adx_tripwire && is_adx_opcode(ip, size)) {
        char msg[160];
        std::snprintf(msg, sizeof(msg),
                      "rip=0x%016llx bytes=%02x %02x %02x %02x %02x",
                      static_cast<unsigned long long>(ep->ContextRecord->Rip),
                      ip[0], ip[1], ip[2], ip[3], ip[4]);
        bx_log_emit(BX_LOG_ERROR, "runtime_veh", "adx_illegal_instruction", msg);
    }

    return EXCEPTION_CONTINUE_SEARCH;
}

void init_config_and_logging() {
    InitializeCriticalSection(&g_log_lock);
    g_log_lock_ready = true;

    char buf[512];
    if (GetEnvironmentVariableA(BX_ENV_PROFILE, buf, sizeof(buf)) > 0) {
        if (_stricmp(buf, "anaconda") == 0) {
            g_config.profile = BX_PROFILE_ANACONDA;
            g_config.title_memory_limit_bytes = 13500ULL * 1024ULL * 1024ULL;
        }
    }
    if (GetEnvironmentVariableA(BX_ENV_MEM_LIMIT_MB, buf, sizeof(buf)) > 0) {
        unsigned long long mb = std::strtoull(buf, nullptr, 10);
        if (mb >= 512) {
            g_config.title_memory_limit_bytes = mb * 1024ULL * 1024ULL;
        }
    }
    if (GetEnvironmentVariableA(BX_ENV_LOG_LEVEL, buf, sizeof(buf)) > 0) {
        if (_stricmp(buf, "error") == 0) g_config.log_level = BX_LOG_ERROR;
        else if (_stricmp(buf, "warn") == 0) g_config.log_level = BX_LOG_WARN;
        else if (_stricmp(buf, "info") == 0) g_config.log_level = BX_LOG_INFO;
        else if (_stricmp(buf, "trace") == 0) g_config.log_level = BX_LOG_TRACE;
    }
    if (GetEnvironmentVariableA(BX_ENV_TRACE_D3D, buf, sizeof(buf)) > 0 && buf[0] == '1') {
        g_config.trace_d3d = 1u;
    }
    if (GetEnvironmentVariableA(BX_ENV_LOG_FILE, buf, sizeof(buf)) > 0) {
        g_log_handle = CreateFileA(buf, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                   nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    }
}

} // namespace

extern "C" {

void bx_log_emit(bx_log_level_t level, const char* subsystem, const char* event, const char* detail) {
    if (level > g_config.log_level) {
        return;
    }
    static const char* kLevels[] = {"ERROR", "WARN", "INFO", "TRACE"};
    const char* lvl = (level <= BX_LOG_TRACE) ? kLevels[level] : "INFO";
    char line[768];
    int n = std::snprintf(
        line, sizeof(line),
        "{\"ts_ms\":%llu,\"tid\":%lu,\"level\":\"%s\",\"sub\":\"%s\",\"event\":\"%s\",\"detail\":\"%s\"}\n",
        static_cast<unsigned long long>(GetTickCount64()),
        static_cast<unsigned long>(GetCurrentThreadId()),
        lvl,
        subsystem ? subsystem : "unknown",
        event ? event : "event",
        detail ? detail : "");
    if (n > 0) {
        write_log_line(line, static_cast<size_t>(n < static_cast<int>(sizeof(line)) ? n : sizeof(line) - 1));
    }
}

void bx_log_unimpl_api(const char* dll_name, const char* symbol_name) {
    char detail[256];
    std::snprintf(detail, sizeof(detail), "%s!%s",
                  dll_name ? dll_name : "?",
                  symbol_name ? symbol_name : "?");
    bx_log_emit(BX_LOG_WARN, "stub", "unimpl_api", detail);
}

/*
 * Unimplemented COM slots are reported **once per slot**. A guest that hits the same stub every
 * frame used to pay a critical section, a WriteFile and an OutputDebugStringA trap per call; the
 * record is identical each time, so the repeat carries no information. The table is a small
 * fixed-size open-addressed set keyed on (iface pointer, slot). A slot that does not fit is still
 * logged, just not remembered, so a flood degrades to the old behaviour rather than dropping a
 * first report.
 */
constexpr size_t kUnimplSlotCap = 1024; /* open-addressed slots; a power of two */
struct UnimplSlot {
    const char* iface;
    uint32_t slot;
    bool used;
};
UnimplSlot g_unimpl_slots[kUnimplSlotCap];
size_t g_unimpl_slot_count = 0;
SRWLOCK g_unimpl_slot_lock = SRWLOCK_INIT;

size_t unimpl_hash(const char* iface, uint32_t slot) {
    /* Pointer bits shifted past the alignment zeros, mixed with the slot. */
    const uint64_t p = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(iface));
    uint64_t h = (p >> 4) ^ (uint64_t{slot} * 0x9E3779B97F4A7C15ull);
    h ^= h >> 29;
    return static_cast<size_t>(h) & (kUnimplSlotCap - 1);
}

/* Returns true when this (iface, slot) has not been reported yet. */
bool first_unimpl_report(const char* iface, uint32_t slot) {
    AcquireSRWLockExclusive(&g_unimpl_slot_lock);
    const size_t start = unimpl_hash(iface, slot);
    bool report = true;
    for (size_t probe = 0; probe < kUnimplSlotCap; ++probe) {
        UnimplSlot& entry = g_unimpl_slots[(start + probe) & (kUnimplSlotCap - 1)];
        if (!entry.used) {
            if (g_unimpl_slot_count < kUnimplSlotCap) {
                entry.iface = iface;
                entry.slot = slot;
                entry.used = true;
                ++g_unimpl_slot_count;
            }
            break;
        }
        if (entry.iface == iface && entry.slot == slot) {
            report = false;
            break;
        }
    }
    ReleaseSRWLockExclusive(&g_unimpl_slot_lock);
    return report;
}

void bx_log_unimpl_vtable(const char* iface_name, uint32_t slot_index, const char* method_name) {
    /*
     * Key on the name pointer, which is a string literal at every call site, so the comparison is
     * a pointer compare rather than a strcmp. Two different interfaces never share a literal.
     */
    if (!first_unimpl_report(iface_name, slot_index)) {
        return;
    }
    char detail[256];
    std::snprintf(detail, sizeof(detail), "%s[%u]::%s",
                  iface_name ? iface_name : "?",
                  slot_index,
                  method_name ? method_name : "?");
    bx_log_emit(BX_LOG_WARN, "com_vtable", "unimpl_vtable", detail);
}

const bx_runtime_config_t* bx_get_runtime_config(void) {
    return &g_config;
}

int bx_veh_install(void) {
    if (!g_veh_handle) {
        g_veh_handle = AddVectoredExceptionHandler(1, bx_veh_handler);
        if (g_veh_handle) {
            read_av_switches();
            // The helper threads below start running only after the loader lock is released; nothing
            // here waits for them. They check g_diag_stop and stop at detach.
            start_write_watch();
            start_code_hits();
            start_sampler();
            start_range_watch();
        }
    }
    return g_veh_handle != nullptr ? 1 : 0;
}

uint64_t bx_veh_get_clwb_trap_count(void) {
    return g_clwb_traps.load(std::memory_order_relaxed);
}

BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID) {
    if (reason == DLL_PROCESS_ATTACH) {
        init_config_and_logging();
        bx_veh_install();
        g_previous_filter = SetUnhandledExceptionFilter(log_unhandled_exception);
        bx_log_emit(BX_LOG_INFO, "runtime_veh", "attached",
                    g_config.profile == BX_PROFILE_ANACONDA ? "profile=anaconda" : "profile=lockhart");
    } else if (reason == DLL_PROCESS_DETACH) {
        // Restore g_previous_filter only when our filter is still the active
        // top-level filter; if the guest installed its own filter after attach,
        // put the guest filter back unchanged. (The frozen .def has no separate
        // uninstall export, so detach performs this bounded pointer swap.)
        const auto current_filter = SetUnhandledExceptionFilter(g_previous_filter);
        if (current_filter != log_unhandled_exception) {
            SetUnhandledExceptionFilter(current_filter);
        }
        // Stop the diagnostics and take them out of the guest's memory: restore watched pages and
        // original code bytes. Nothing waits for the helper threads (that would deadlock on the
        // loader lock); they stop at their next step.
        g_diag_stop = true;
        disarm_diagnostics();
        if (g_veh_handle) {
            RemoveVectoredExceptionHandler(g_veh_handle);
            g_veh_handle = nullptr;
        }
        // A helper thread may still be inside write_log_line when this runs. While any helper was
        // started, the log handle and its lock are left alive (the process is ending, or the DLL is
        // being unloaded with threads that only touch them); otherwise they are released.
        if (g_diag_threads.load() == 0 && g_log_handle != INVALID_HANDLE_VALUE) {
            CloseHandle(g_log_handle);
            g_log_handle = INVALID_HANDLE_VALUE;
        }
        if (g_diag_threads.load() == 0 && g_log_lock_ready) {
            DeleteCriticalSection(&g_log_lock);
            g_log_lock_ready = false;
        }
    }
    return TRUE;
}

} // extern "C"
