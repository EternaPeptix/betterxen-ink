#include <windows.h>
#include <unknwn.h>

#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>

namespace {

constexpr uint32_t gamepad_kind = 0x00040000;
constexpr uint32_t keyboard_kind = 0x10;
constexpr uint32_t connected = 1;
constexpr uint32_t input_enabled = 2;
constexpr GUID device_iid = {0x31dd86fb, 0x4c1b, 0x408a, {0x86, 0x8f, 0x43, 0x9b, 0x3c, 0xd4, 0x71, 0x25}};
constexpr GUID reading_iid = {0x2156947a, 0xe1fa, 0x4de0, {0xa3, 0x0b, 0xd8, 0x12, 0x93, 0x1d, 0xbd, 0x8d}};
struct State {
    uint32_t buttons;
    float lt, rt, lx, ly, rx, ry;
};
static_assert(sizeof(State) == 28);

template <typename Fn>
Fn slot(IUnknown* object, unsigned index) {
    return reinterpret_cast<Fn>((*reinterpret_cast<void***>(object))[index]);
}

using Create = HRESULT (WINAPI*)(void**);
using Current = HRESULT (WINAPI*)(IUnknown*, uint32_t, IUnknown*, IUnknown**);
using DeviceCallback = void (WINAPI*)(uint64_t, void*, IUnknown*, uint64_t, uint32_t, uint32_t);
using Register = HRESULT (WINAPI*)(IUnknown*, IUnknown*, uint32_t, uint32_t, uint32_t, void*, DeviceCallback, uint64_t*);
using Unregister = bool (WINAPI*)(IUnknown*, uint64_t, uint64_t);
using StateFn = bool (WINAPI*)(IUnknown*, State*);
using Sequence = uint64_t (WINAPI*)(IUnknown*, uint32_t);

struct Notification {
    unsigned count = 0;
    uint64_t token = 0;
    uint64_t timestamp = 0;
    uint32_t current = 0;
    uint32_t previous = 0;
    IUnknown* device = nullptr;
};

void WINAPI note_device(uint64_t token, void* context, IUnknown* device, uint64_t timestamp,
                        uint32_t current, uint32_t previous) {
    auto& result = *static_cast<Notification*>(context);
    result = {result.count + 1, token, timestamp, current, previous, device};
}

void pump_messages() {
    MSG message;
    while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
}

bool focus_window(HWND window) {
    SetForegroundWindow(window);
    for (unsigned i = 0; i < 40; ++i) {
        pump_messages();
        if (GetForegroundWindow() == window) return true;
        Sleep(10);
    }
    return false;
}

template <size_t N>
bool keys(const std::array<WORD, N>& bindings, bool down) {
    std::array<INPUT, N> events{};
    for (size_t i = 0; i < N; ++i) {
        events[i].type = INPUT_KEYBOARD;
        events[i].ki.wVk = bindings[i];
        events[i].ki.dwFlags = down ? 0 : KEYEVENTF_KEYUP;
    }
    const bool ok = SendInput(static_cast<UINT>(N), events.data(), sizeof(INPUT)) == N;
    for (unsigned i = 0; i < 4; ++i) {
        pump_messages();
        Sleep(10);
    }
    return ok;
}

uint32_t read_u32(const unsigned char* bytes, size_t offset) {
    uint32_t value;
    std::memcpy(&value, bytes + offset, sizeof(value));
    return value;
}

#define REQUIRE(expr) do { if (!(expr)) { \
    std::fprintf(stderr, "FAIL: GameInput keyboard line %d: %s\n", __LINE__, #expr); return 1; \
} } while (false)

} // namespace

int main() {
    HMODULE module = LoadLibraryW(L"GameInput.dll");
    REQUIRE(module);
    const auto create = reinterpret_cast<Create>(reinterpret_cast<void*>(GetProcAddress(module, MAKEINTRESOURCEA(1))));
    REQUIRE(create);
    IUnknown* game_input = nullptr;
    REQUIRE(create(reinterpret_cast<void**>(&game_input)) == S_OK && game_input);
    const auto current = slot<Current>(game_input, 4);
    const auto register_device = slot<Register>(game_input, 9);
    const auto unregister = slot<Unregister>(game_input, 13);

    Notification pad{};
    uint64_t token = 0;
    REQUIRE(register_device(game_input, nullptr, gamepad_kind, connected, 2, &pad, note_device, &token) == S_OK);
    REQUIRE(pad.count == 1 && pad.token == token && pad.device && pad.timestamp);
    REQUIRE(pad.current == (connected | input_enabled) && pad.previous == 0);
    REQUIRE(unregister(game_input, token, 10000));

    Notification filtered{};
    REQUIRE(register_device(game_input, nullptr, keyboard_kind, connected, 2, &filtered, note_device, &token) == S_OK);
    REQUIRE(filtered.count == 0 && unregister(game_input, token, 10000));
    REQUIRE(register_device(game_input, pad.device, gamepad_kind, connected, 0, &filtered, note_device, &token) == S_OK);
    REQUIRE(filtered.count == 0 && unregister(game_input, token, 10000));

    void* interface_pointer = nullptr;
    REQUIRE(pad.device->QueryInterface(device_iid, &interface_pointer) == S_OK && interface_pointer == pad.device);
    static_cast<IUnknown*>(interface_pointer)->Release();
    using Info = const unsigned char* (WINAPI*)(IUnknown*);
    const auto info = slot<Info>(pad.device, 3)(pad.device);
    REQUIRE(info && read_u32(info, 0) == 320 && read_u32(info, 104) == gamepad_kind);
    using Find = HRESULT (WINAPI*)(IUnknown*, const void*, IUnknown**);
    IUnknown* found = nullptr;
    REQUIRE(slot<Find>(game_input, 16)(game_input, info + 32, &found) == S_OK && found == pad.device);
    found->Release();

    IUnknown* resting = nullptr;
    REQUIRE(current(game_input, gamepad_kind, pad.device, &resting) == S_OK && resting);
    REQUIRE(resting->QueryInterface(reading_iid, &interface_pointer) == S_OK && interface_pointer == resting);
    static_cast<IUnknown*>(interface_pointer)->Release();
    const auto state = slot<StateFn>(resting, 22);
    const auto sequence = slot<Sequence>(resting, 4);
    using GetDevice = void (WINAPI*)(IUnknown*, IUnknown**);
    slot<GetDevice>(resting, 6)(resting, &found);
    REQUIRE(found == pad.device);
    found->Release();
    State neutral{};
    REQUIRE(state(resting, &neutral) && neutral.buttons == 0 && neutral.lx == 0 && neutral.rt == 0);
    REQUIRE(sequence(resting, gamepad_kind) != 0 && sequence(resting, keyboard_kind) == 0);
    IUnknown* invalid = resting;
    REQUIRE(current(game_input, gamepad_kind, game_input, &invalid) == static_cast<HRESULT>(0x838a0002u) && !invalid);

    HWND window = CreateWindowExW(0, L"STATIC", L"BetterXen keyboard conformance",
                                  WS_VISIBLE | WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT,
                                  300, 150, nullptr, nullptr, GetModuleHandleW(nullptr), nullptr);
    REQUIRE(window && focus_window(window));
    const std::array<WORD, 7> bindings{VK_RETURN, VK_LEFT, 'W', 'D', 'J', 'C', 'Q'};
    const bool keydown = keys(bindings, true);
    IUnknown* active = nullptr;
    const HRESULT active_result = current(game_input, gamepad_kind, pad.device, &active);

    ShowWindow(window, SW_HIDE);
    pump_messages();
    IUnknown* unfocused = nullptr;
    const HRESULT unfocused_result = current(game_input, gamepad_kind, pad.device, &unfocused);
    const bool keyup = keys(bindings, false);
    DestroyWindow(window);

    REQUIRE(keydown && keyup && active_result == S_OK && active);
    REQUIRE(unfocused_result == S_OK && unfocused);
    State pressed{};
    REQUIRE(state(active, &pressed));
    REQUIRE(pressed.buttons == (0x4 | 0x100 | 0x400));
    REQUIRE(pressed.lt == 0 && pressed.rt == 1);
    REQUIRE(std::fabs(pressed.lx - 0.70710678f) < 0.001f && std::fabs(pressed.ly - 0.70710678f) < 0.001f);
    REQUIRE(pressed.rx == -1 && pressed.ry == 0);
    REQUIRE(state(resting, &neutral) && neutral.buttons == 0);
    REQUIRE(state(unfocused, &neutral) && neutral.buttons == 0 && neutral.rt == 0 && neutral.lx == 0);
    REQUIRE(sequence(active, gamepad_kind) > sequence(resting, gamepad_kind));
    REQUIRE(sequence(unfocused, gamepad_kind) > sequence(active, gamepad_kind));

    unfocused->Release();
    active->Release();
    resting->Release();
    game_input->Release();
    FreeLibrary(module);
    std::puts("PASS: GameInput v0 keyboard gamepad enumeration, state, and foreground handling");
    return 0;
}
