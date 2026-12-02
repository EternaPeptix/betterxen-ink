# BCPack through the inferred Xbox DirectStorage queue (IDStorageQueueX).
add_executable(test_xcrdapi_bcpack main.cpp)
target_compile_definitions(test_xcrdapi_bcpack PRIVATE WIDL_EXPLICIT_AGGREGATE_RETURNS)
target_include_directories(test_xcrdapi_bcpack PRIVATE "${BX_ABI_INCLUDE_DIR}" "${BX_ROOT_DIR}/shims/xcrdapi/dstorage")
target_link_libraries(test_xcrdapi_bcpack PRIVATE xcrdapi bx_runtime_veh kernel32)
