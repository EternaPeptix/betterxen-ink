# SPDX-License-Identifier: GPL-3.0-or-later
# M5 soak lane: a bounded, in-process mixed workload (D3D12 resources, a fixed
# warm-up compute-PSO set reused in steady state, xmem allocate/free, XCRDAPI
# memory-to-memory DirectStorage copy, xgameruntime init) with a per-iteration
# working-set sample and a bounded-memory gate on steady-state growth. A separate,
# ungated create/destroy probe reports retained bytes per PSO; --pso-churn restores
# the original per-iteration PSO churn for comparison.
# Reuses the cached DXC 1.9.2609 fill_cs66 DXIL blob from d3dmetal-harness, like
# test_shader_gate. psapi is linked for GetProcessMemoryInfo.
add_executable(test_m5_soak main.cpp)
target_include_directories(test_m5_soak PRIVATE
    "${BX_ABI_INCLUDE_DIR}"
    "${BX_ROOT_DIR}/shims/xcrdapi"
    "${BX_ROOT_DIR}/shader-transpiler/crates/d3dmetal-harness/probe/shaders"
)
target_compile_options(test_m5_soak PRIVATE -Wall -Wextra -Werror)
target_link_options(test_m5_soak PRIVATE -Wl,--no-insert-timestamp)
target_link_libraries(test_m5_soak PRIVATE d3d12 dxguid psapi)
