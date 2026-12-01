/*
 * BX_CONTINUE_ASSERTS=1 (bx_runtime_veh diagnostic): an int3 in the main executable is stepped
 * over, as a continuable assert is when no debugger takes it; an int3 anywhere else is not.
 *
 * The test sets the switch, then executes an int3 in its own code twice (the same address, so the
 * second is a repeat) and once in a page outside any module. A vectored handler of its own,
 * registered after bx_runtime_veh's, counts every breakpoint that reaches it and steps over it so
 * the test can report: the executable's int3s must never reach it, the other one must. Stepping
 * over must leave the thread's last-error value as it was.
 */
#include <windows.h>

#include <cstdint>
#include <cstdio>
#include <cstring>

extern "C" uint64_t bx_veh_get_clwb_trap_count(void);

namespace {

volatile LONG g_exe_reached = 0;
volatile LONG g_other_reached = 0;
uintptr_t g_other_page = 0;

LONG CALLBACK last_handler(PEXCEPTION_POINTERS ep) {
    if (ep->ExceptionRecord->ExceptionCode != EXCEPTION_BREAKPOINT) return EXCEPTION_CONTINUE_SEARCH;
    const auto at = reinterpret_cast<uintptr_t>(ep->ExceptionRecord->ExceptionAddress);
    if (g_other_page && at >= g_other_page && at < g_other_page + 4096) {
        InterlockedIncrement(&g_other_reached);
    } else {
        InterlockedIncrement(&g_exe_reached);
    }
    ep->ContextRecord->Rip = at + 1;
    return EXCEPTION_CONTINUE_EXECUTION;
}

__attribute__((noinline)) int assert_site(int value) {
    __asm__ volatile("int3" ::: "memory");
    return value + 1;
}

}  // namespace

int main() {
    SetErrorMode(SEM_NOGPFAULTERRORBOX);
    // Keep a static import on bx_runtime_veh.dll so its handler is installed at load.
    volatile uint64_t attached = bx_veh_get_clwb_trap_count();
    (void)attached;
    SetEnvironmentVariableA("BX_CONTINUE_ASSERTS", "1");
    AddVectoredExceptionHandler(0, last_handler);

    SetLastError(0x1234);
    int value = assert_site(1);
    value = assert_site(value);
    const DWORD last_error = GetLastError();

    // An int3 outside any module: int3; ret.
    auto* page = static_cast<uint8_t*>(VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE));
    if (!page) return 1;
    g_other_page = reinterpret_cast<uintptr_t>(page);
    page[0] = 0xCC;
    page[1] = 0xC3;
    FlushInstructionCache(GetCurrentProcess(), page, 2);
    reinterpret_cast<void (*)()>(page)();

    int failed = 0;
    if (value != 3) {
        std::fprintf(stderr, "FAIL: test_veh_continue_asserts: execution after the int3 did not continue (value %d)\n", value);
        ++failed;
    }
    if (last_error != 0x1234) {
        std::fprintf(stderr, "FAIL: test_veh_continue_asserts: a stepped-over int3 changed the last-error value (0x%lx)\n",
                     static_cast<unsigned long>(last_error));
        ++failed;
    }
    if (g_exe_reached != 0) {
        std::fprintf(stderr, "FAIL: test_veh_continue_asserts: %ld int3s in the executable were not stepped over\n",
                     static_cast<long>(g_exe_reached));
        ++failed;
    }
    if (g_other_reached != 1) {
        std::fprintf(stderr, "FAIL: test_veh_continue_asserts: an int3 outside the executable must be left alone (reached %ld)\n",
                     static_cast<long>(g_other_reached));
        ++failed;
    }
    VirtualFree(page, 0, MEM_RELEASE);
    if (failed) return 1;
    std::puts("PASS: test_veh_continue_asserts");
    return 0;
}
