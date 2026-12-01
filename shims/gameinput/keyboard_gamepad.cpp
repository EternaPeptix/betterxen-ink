#include "keyboard_gamepad.h"

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdio>
#include <cstring>
#include <new>

#include "bx_log.h"

namespace keyboard_gamepad {
namespace {

// Legacy GameInput v0 interface identities and Win64 data layouts.
constexpr GUID device_iid = {0x31dd86fb, 0x4c1b, 0x408a, {0x86, 0x8f, 0x43, 0x9b, 0x3c, 0xd4, 0x71, 0x25}};
constexpr GUID reading_iid = {0x2156947a, 0xe1fa, 0x4de0, {0xa3, 0x0b, 0xd8, 0x12, 0x93, 0x1d, 0xbd, 0x8d}};

struct GamepadState {
    uint32_t buttons;
    float left_trigger;
    float right_trigger;
    float left_x;
    float left_y;
    float right_x;
    float right_y;
};
static_assert(sizeof(GamepadState) == 28);

struct BatteryState {
    float rate, max_rate, remaining, capacity;
    uint32_t status;
};
static_assert(sizeof(BatteryState) == 20);

struct DeviceString {
    uint32_t bytes;
    uint32_t code_points;
    const char* text;
};

using DeviceId = std::array<uint8_t, 32>;
constexpr DeviceId device_id{{'B', 'e', 't', 't', 'e', 'r', 'X', 'e', 'n', '-', 'K', 'e', 'y', 'b', 'o', 'a', 'r', 'd'}};
constexpr char device_name[] = "BetterXen Keyboard Gamepad";
constexpr DeviceString display_name{
    sizeof(device_name) - 1, sizeof(device_name) - 1, device_name,
};
// Menu, View, A/B/X/Y, D-pad, shoulders, and stick clicks, in v0 label order.
constexpr std::array<uint32_t, 14> gamepad_labels{{4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 18, 17, 20}};

// The virtual device supplies only fixed-format gamepad data. The arrays group
// the zero-valued v0 metadata for raw reports, other input kinds, and motors.
struct DeviceInfo {
    uint32_t size;
    uint16_t vendor_id, product_id, revision;
    uint8_t interface_number, collection_number;
    uint16_t usage_page, usage;
    uint16_t hardware_version[4], firmware_version[4];
    DeviceId id, root_id;
    int32_t family;
    uint32_t capabilities, supported_input, supported_rumble;
    uint32_t counts[12];
    const void* other_input_info[12];
    const uint32_t* gamepad_info;
    const void* wheel_navigation_motor_info[4];
    const DeviceString* display_name;
    const void* device_strings;
    const void* descriptor;
};
static_assert(sizeof(DeviceInfo) == 320);
static_assert(offsetof(DeviceInfo, id) == 32);
static_assert(offsetof(DeviceInfo, supported_input) == 104);
static_assert(offsetof(DeviceInfo, gamepad_info) == 256);
static_assert(offsetof(DeviceInfo, display_name) == 296);

constexpr DeviceInfo device_info{
    .size = sizeof(DeviceInfo),
    .vendor_id = 0,
    .product_id = 0,
    .revision = 0,
    .interface_number = 0,
    .collection_number = 0,
    .usage_page = 1,
    .usage = 5,
    .hardware_version = {},
    .firmware_version = {},
    .id = device_id,
    .root_id = device_id,
    .family = -1, // GameInputFamilyVirtual
    .capabilities = 0,
    .supported_input = input_kind,
    .supported_rumble = 0,
    .counts = {},
    .other_input_info = {},
    .gamepad_info = gamepad_labels.data(),
    .wheel_navigation_motor_info = {},
    .display_name = &display_name,
    .device_strings = nullptr,
    .descriptor = nullptr,
};

#define DEVICE_STUB(slot, method) BX_VTABLE_STUB_LOG("IGameInputDevice", slot, method)
#define READING_STUB(slot, method) BX_VTABLE_STUB_LOG("IGameInputReading", slot, method)

class Device final : public IUnknown {
    LONG refs_ = 1; // The shim owns one reference for the lifetime of the device.

public:
    HRESULT WINAPI QueryInterface(REFIID iid, void** out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid != IID_IUnknown && iid != device_iid) return E_NOINTERFACE;
        AddRef();
        *out = this;
        return S_OK;
    }
    ULONG WINAPI AddRef() override { return InterlockedIncrement(&refs_); }
    ULONG WINAPI Release() override { return InterlockedDecrement(&refs_); }

    virtual const DeviceInfo* WINAPI GetDeviceInfo() { return &device_info; }
    virtual uint32_t WINAPI GetDeviceStatus() { return device_status; }
    virtual void WINAPI GetBatteryState(BatteryState* out) { if (out) *out = {}; }
    virtual HRESULT WINAPI CreateForceFeedbackEffect(uint32_t, const void*, void** out) {
        DEVICE_STUB(6, "CreateForceFeedbackEffect");
        if (out) *out = nullptr;
        return E_NOTIMPL;
    }
    virtual bool WINAPI IsForceFeedbackMotorPoweredOn(uint32_t) { return false; }
    virtual void WINAPI SetForceFeedbackMotorGain(uint32_t, float) { DEVICE_STUB(8, "SetForceFeedbackMotorGain"); }
    virtual HRESULT WINAPI SetHapticMotorState(uint32_t, const void*) {
        DEVICE_STUB(9, "SetHapticMotorState");
        return E_NOTIMPL;
    }
    virtual void WINAPI SetRumbleState(const void*) { DEVICE_STUB(10, "SetRumbleState"); }
    virtual void WINAPI SetInputSynchronizationState(bool) { DEVICE_STUB(11, "SetInputSynchronizationState"); }
    virtual void WINAPI SendInputSynchronizationHint() { DEVICE_STUB(12, "SendInputSynchronizationHint"); }
    virtual void WINAPI PowerOff() { DEVICE_STUB(13, "PowerOff"); }
    virtual HRESULT WINAPI CreateRawDeviceReport(uint32_t, uint32_t, void** out) {
        DEVICE_STUB(14, "CreateRawDeviceReport");
        if (out) *out = nullptr;
        return E_NOTIMPL;
    }
    virtual HRESULT WINAPI GetRawDeviceFeature(uint32_t, void** out) {
        DEVICE_STUB(15, "GetRawDeviceFeature");
        if (out) *out = nullptr;
        return E_NOTIMPL;
    }
    virtual HRESULT WINAPI SetRawDeviceFeature(void*) {
        DEVICE_STUB(16, "SetRawDeviceFeature");
        return E_NOTIMPL;
    }
    virtual HRESULT WINAPI SendRawDeviceOutput(void*) {
        DEVICE_STUB(17, "SendRawDeviceOutput");
        return E_NOTIMPL;
    }
    virtual HRESULT WINAPI SendRawDeviceOutputWithResponse(void*, void** out) {
        DEVICE_STUB(18, "SendRawDeviceOutputWithResponse");
        if (out) *out = nullptr;
        return E_NOTIMPL;
    }
    virtual HRESULT WINAPI ExecuteRawDeviceIoControl(uint32_t, size_t, const void*, size_t, void*, size_t* out) {
        DEVICE_STUB(19, "ExecuteRawDeviceIoControl");
        if (out) *out = 0;
        return E_NOTIMPL;
    }
    virtual bool WINAPI AcquireExclusiveRawDeviceAccess(uint64_t) {
        DEVICE_STUB(20, "AcquireExclusiveRawDeviceAccess");
        return false;
    }
    virtual void WINAPI ReleaseExclusiveRawDeviceAccess() { DEVICE_STUB(21, "ReleaseExclusiveRawDeviceAccess"); }
};
Device virtual_device;

bool pressed(int key) { return (GetAsyncKeyState(key) & 0x8000) != 0; }

bool owns_foreground() {
    const HWND foreground = GetForegroundWindow();
    DWORD pid = 0;
    return foreground && GetWindowThreadProcessId(foreground, &pid) && pid == GetCurrentProcessId();
}

void sample_stick(int left, int right, int down, int up, float& x, float& y) {
    x = static_cast<float>(pressed(right) - pressed(left));
    y = static_cast<float>(pressed(up) - pressed(down));
    if (x != 0 && y != 0) {
        constexpr float diagonal = 0.70710678f;
        x *= diagonal;
        y *= diagonal;
    }
}

/* Diagnostic (off unless BX_INPUT_SCRIPT is set): scripted gamepad presses, so an unattended run
   can get past screens that wait for input without window focus. The script is a comma-separated
   list of BUTTON@SECONDS, for example "A@40,DOWN@50.5,A@52"; each press holds the button for
   300 ms, timed from the first reading of the keyboard gamepad. Buttons: MENU VIEW A B X Y UP DOWN
   LEFT RIGHT. Each press is logged once (input_script); an entry it cannot read is logged and
   skipped. */
struct ScriptedPress {
    uint32_t button;
    uint64_t at_ms;
};
constexpr size_t kMaxScriptedPresses = 128;
constexpr uint64_t kScriptedHoldMs = 300;

struct InputScript {
    ScriptedPress presses[kMaxScriptedPresses];
    std::atomic<bool> logged[kMaxScriptedPresses];
    size_t count = 0;
    uint64_t start_ms = 0;
};

uint32_t script_button(const char* name, size_t length) {
    constexpr struct { const char* name; uint32_t bit; } names[] = {
        {"MENU", 0x1}, {"VIEW", 0x2}, {"A", 0x4}, {"B", 0x8}, {"X", 0x10},
        {"Y", 0x20}, {"UP", 0x40}, {"DOWN", 0x80}, {"LEFT", 0x100}, {"RIGHT", 0x200},
    };
    for (const auto& n : names) {
        if (std::strlen(n.name) == length && std::strncmp(n.name, name, length) == 0) return n.bit;
    }
    return 0;
}

InputScript* load_script() {
    char spec[2048] = {};
    const DWORD n = GetEnvironmentVariableA("BX_INPUT_SCRIPT", spec, sizeof(spec));
    if (n == 0 || n >= sizeof(spec)) return nullptr;
    auto* script = new (std::nothrow) InputScript();
    if (!script) return nullptr;
    for (const char* item = spec; *item && script->count < kMaxScriptedPresses;) {
        const char* end = std::strchr(item, ',');
        const size_t length = end ? static_cast<size_t>(end - item) : std::strlen(item);
        const char* at = static_cast<const char*>(std::memchr(item, '@', length));
        char seconds[32] = {};
        uint32_t button = 0;
        if (at && static_cast<size_t>(item + length - at - 1) < sizeof(seconds)) {
            std::memcpy(seconds, at + 1, static_cast<size_t>(item + length - at - 1));
            button = script_button(item, static_cast<size_t>(at - item));
        }
        char* parsed_end = nullptr;
        const double when = std::strtod(seconds, &parsed_end);
        if (button && parsed_end != seconds && *parsed_end == 0 && when >= 0) {
            script->presses[script->count++] = {button, static_cast<uint64_t>(when * 1000.0)};
        } else {
            char detail[96];
            std::snprintf(detail, sizeof(detail), "unreadable entry '%.*s' skipped", static_cast<int>(length < 40 ? length : 40), item);
            bx_log_emit(BX_LOG_WARN, "gameinput", "input_script", detail);
        }
        item = end ? end + 1 : item + length;
    }
    script->start_ms = GetTickCount64();
    return script;
}

uint32_t scripted_buttons() {
    static InputScript* const script = load_script();
    if (!script) return 0;
    const uint64_t now = GetTickCount64() - script->start_ms;
    uint32_t buttons = 0;
    for (size_t i = 0; i < script->count; ++i) {
        const ScriptedPress& press = script->presses[i];
        if (now < press.at_ms || now >= press.at_ms + kScriptedHoldMs) continue;
        buttons |= press.button;
        if (!script->logged[i].exchange(true)) {
            char detail[96];
            std::snprintf(detail, sizeof(detail), "scripted press 0x%x at %.1f s", press.button, now / 1000.0);
            bx_log_emit(BX_LOG_INFO, "gameinput", "input_script", detail);
        }
    }
    return buttons;
}

GamepadState sample_keyboard() {
    GamepadState state{};
    const uint32_t scripted = scripted_buttons();
    if (!owns_foreground()) {
        state.buttons = scripted;
        return state;
    }

    constexpr struct KeyBinding { int key; uint32_t button; } buttons[] = {
        {'P', 0x1}, {VK_TAB, 0x2}, {VK_RETURN, 0x4}, {VK_SPACE, 0x4},
        {VK_ESCAPE, 0x8}, {VK_BACK, 0x8}, {'X', 0x10}, {'Y', 0x20},
        {VK_UP, 0x40}, {VK_DOWN, 0x80}, {VK_LEFT, 0x100}, {VK_RIGHT, 0x200},
        {'Q', 0x400}, {'E', 0x800}, {'F', 0x1000}, {'H', 0x2000},
    };
    for (const auto& binding : buttons) {
        if (pressed(binding.key)) state.buttons |= binding.button;
    }
    state.left_trigger = pressed('Z') ? 1.0f : 0.0f;
    state.right_trigger = pressed('C') ? 1.0f : 0.0f;
    sample_stick('A', 'D', 'S', 'W', state.left_x, state.left_y);
    sample_stick('J', 'L', 'K', 'I', state.right_x, state.right_y);
    if (!owns_foreground()) state = GamepadState{};
    state.buttons |= scripted;
    return state;
}

struct Sample {
    GamepadState state{};
    uint64_t sequence = 0;
    uint64_t timestamp = 0;
};

SRWLOCK sample_lock = SRWLOCK_INIT;
Sample latest;

Sample sample() {
    AcquireSRWLockExclusive(&sample_lock);
    const GamepadState state = sample_keyboard();
    if (!latest.sequence || std::memcmp(&state, &latest.state, sizeof(state)) != 0) {
        latest = {state, latest.sequence + 1, GetTickCount64() * 1000};
    }
    const Sample snapshot = latest;
    ReleaseSRWLockExclusive(&sample_lock);
    return snapshot;
}

class Reading final : public IUnknown {
    LONG refs_ = 1;
    const Sample sample_;

public:
    explicit Reading(const Sample& value) : sample_(value) {}
    HRESULT WINAPI QueryInterface(REFIID iid, void** out) override {
        if (!out) return E_POINTER;
        *out = nullptr;
        if (iid != IID_IUnknown && iid != reading_iid) return E_NOINTERFACE;
        AddRef();
        *out = this;
        return S_OK;
    }
    ULONG WINAPI AddRef() override { return InterlockedIncrement(&refs_); }
    ULONG WINAPI Release() override {
        const auto left = InterlockedDecrement(&refs_);
        if (!left) delete this;
        return left;
    }

    virtual uint32_t WINAPI GetInputKind() { return input_kind; }
    virtual uint64_t WINAPI GetSequenceNumber(uint32_t kind) { return kind & input_kind ? sample_.sequence : 0; }
    virtual uint64_t WINAPI GetTimestamp() { return sample_.timestamp; }
    virtual void WINAPI GetDevice(void** out) {
        if (!out) return;
        virtual_device.AddRef();
        *out = &virtual_device;
    }
    virtual bool WINAPI GetRawReport(void** out) {
        if (out) *out = nullptr;
        return false;
    }
    virtual uint32_t WINAPI GetControllerAxisCount() { return 0; }
    virtual uint32_t WINAPI GetControllerAxisState(uint32_t, float*) { return 0; }
    virtual uint32_t WINAPI GetControllerButtonCount() { return 0; }
    virtual uint32_t WINAPI GetControllerButtonState(uint32_t, bool*) { return 0; }
    virtual uint32_t WINAPI GetControllerSwitchCount() { return 0; }
    virtual uint32_t WINAPI GetControllerSwitchState(uint32_t, uint32_t*) { return 0; }
    virtual uint32_t WINAPI GetKeyCount() { return 0; }
    virtual uint32_t WINAPI GetKeyState(uint32_t, void*) { return 0; }
    virtual bool WINAPI GetMouseState(void*) { READING_STUB(16, "GetMouseState"); return false; }
    virtual uint32_t WINAPI GetTouchCount() { return 0; }
    virtual uint32_t WINAPI GetTouchState(uint32_t, void*) { return 0; }
    virtual bool WINAPI GetMotionState(void*) { READING_STUB(19, "GetMotionState"); return false; }
    virtual bool WINAPI GetArcadeStickState(void*) { READING_STUB(20, "GetArcadeStickState"); return false; }
    virtual bool WINAPI GetFlightStickState(void*) { READING_STUB(21, "GetFlightStickState"); return false; }
    virtual bool WINAPI GetGamepadState(GamepadState* out) {
        if (!out) return false;
        *out = sample_.state;
        static std::atomic_flag reported;
        if ((out->buttons || out->left_trigger || out->right_trigger || out->left_x || out->left_y ||
             out->right_x || out->right_y) && !reported.test_and_set(std::memory_order_relaxed)) {
            bx_log_emit(BX_LOG_INFO, "gameinput", "keyboard_gamepad_input",
                        "guest read a non-neutral keyboard gamepad state");
        }
        return true;
    }
    virtual bool WINAPI GetRacingWheelState(void*) { READING_STUB(23, "GetRacingWheelState"); return false; }
    virtual bool WINAPI GetUiNavigationState(void*) { READING_STUB(24, "GetUiNavigationState"); return false; }
};

} // namespace

IUnknown* device() { return &virtual_device; }

bool has_id(const void* id) {
    return id && std::memcmp(id, device_id.data(), device_id.size()) == 0;
}

HRESULT read(void** out) {
    *out = new (std::nothrow) Reading(sample());
    return *out ? S_OK : E_OUTOFMEMORY;
}

} // namespace keyboard_gamepad
