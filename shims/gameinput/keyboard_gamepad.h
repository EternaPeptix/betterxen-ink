#pragma once

#include <windows.h>
#include <unknwn.h>
#include <cstdint>

namespace keyboard_gamepad {

constexpr uint32_t input_kind = 0x00040000;
constexpr uint32_t device_status = 0x3; // connected and input enabled
constexpr HRESULT device_not_found = static_cast<HRESULT>(0x838a0002u);

IUnknown* device();
bool has_id(const void* id);
HRESULT read(void** out);

} // namespace keyboard_gamepad
