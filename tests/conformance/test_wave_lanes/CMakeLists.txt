# M3-C1: the wave-lane merge, exercised without a GPU.
# A [WaveSize(64)] console pipeline must be refused, not passed.
add_executable(test_wave_lanes main.cpp
    ${BX_ROOT_DIR}/shims/d3d12_xs/console_shaders.cpp
    ${BX_ROOT_DIR}/shims/d3d12_xs/shader_gate.cpp)
target_include_directories(test_wave_lanes
    PRIVATE "${BX_ABI_INCLUDE_DIR}"
    PRIVATE "${BX_ROOT_DIR}/shims/d3d12_xs")
target_link_libraries(test_wave_lanes PRIVATE bx_runtime_veh kernel32)
