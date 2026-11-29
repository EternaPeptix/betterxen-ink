add_executable(test_veh_diagnostics main.cpp)
target_include_directories(test_veh_diagnostics PRIVATE "${BX_ABI_INCLUDE_DIR}")
target_link_libraries(test_veh_diagnostics PRIVATE bx_runtime_veh kernel32)
# A fixed image base: the parent passes its own code address to the child's BX_VEH_HIT, which is
# armed before the child's main runs.
target_link_options(test_veh_diagnostics PRIVATE -Wl,--disable-dynamicbase)
