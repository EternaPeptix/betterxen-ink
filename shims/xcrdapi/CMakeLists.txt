# Vendored NVIDIA libdeflate GDeflate decoder (decompression only).
# See libdeflate/README.md for the pinned commit and licenses.
add_library(xcrdapi_gdeflate OBJECT
    libdeflate/lib/deflate_decompress.c
    libdeflate/lib/gdeflate_decompress.c
    libdeflate/lib/utils.c
    libdeflate/lib/x86/cpu_features.c
    libdeflate/lib/arm/cpu_features.c
)
target_include_directories(xcrdapi_gdeflate PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/libdeflate")
# libdeflate is C; the shim-wide C++ flags do not apply. Its own -Wsign-compare
# warnings are left off so the project warning set stays meaningful.
target_compile_options(xcrdapi_gdeflate PRIVATE -O2 -fvisibility=hidden -w)

bx_add_shim_dll(xcrdapi XCRDAPI XCRDAPI.def
    xcrdapi.cpp
    gdeflate.cpp
    $<TARGET_OBJECTS:xcrdapi_gdeflate>
    zlib_inflate.cpp
)
target_include_directories(xcrdapi PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/dstorage")
target_link_libraries(xcrdapi PRIVATE bx_runtime_veh kernel32 uuid)
target_compile_definitions(xcrdapi PRIVATE WIDL_EXPLICIT_AGGREGATE_RETURNS)
