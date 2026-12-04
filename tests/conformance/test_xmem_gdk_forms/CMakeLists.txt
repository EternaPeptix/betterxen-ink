add_executable(test_xmem_gdk_forms main.cpp)
target_include_directories(test_xmem_gdk_forms PRIVATE "${BX_ABI_INCLUDE_DIR}")
target_link_libraries(test_xmem_gdk_forms PRIVATE xmem kernel32)
