# M3-D2: the console-shader disk cache, exercised without a GPU.
# Same HLSL source twice: the second read must be a hit.
add_executable(test_console_cache main.cpp ${BX_ROOT_DIR}/shims/d3d12_xs/console_shaders.cpp)
target_include_directories(test_console_cache
    PRIVATE "${BX_ABI_INCLUDE_DIR}"
    PRIVATE "${BX_ROOT_DIR}/shims/d3d12_xs")
target_link_libraries(test_console_cache PRIVATE bx_runtime_veh kernel32)
