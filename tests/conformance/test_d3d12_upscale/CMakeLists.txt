# SPDX-License-Identifier: GPL-3.0-or-later
add_executable(test_d3d12_upscale main.cpp)
target_compile_options(test_d3d12_upscale PRIVATE -Wall -Wextra -Werror)
target_link_options(test_d3d12_upscale PRIVATE -Wl,--no-insert-timestamp)
target_link_libraries(test_d3d12_upscale PRIVATE d3d12 dxgi dxguid d3dcompiler)
