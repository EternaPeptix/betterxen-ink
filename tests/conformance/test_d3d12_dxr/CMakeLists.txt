# SPDX-License-Identifier: GPL-3.0-or-later
add_executable(test_d3d12_dxr main.cpp)
target_include_directories(test_d3d12_dxr PRIVATE "${BX_ABI_INCLUDE_DIR}")
target_compile_options(test_d3d12_dxr PRIVATE -Wall -Wextra -Werror)
target_link_options(test_d3d12_dxr PRIVATE -Wl,--no-insert-timestamp)
target_link_libraries(test_d3d12_dxr PRIVATE d3d12 dxgi dxguid bx_runtime_veh)
