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
set(BX_BCPACK_STATICLIB "${BX_ROOT_DIR}/target/x86_64-pc-windows-gnu/release/libbx_bcpack.a")
if(NOT EXISTS "${BX_BCPACK_STATICLIB}")
    message(FATAL_ERROR "Missing ${BX_BCPACK_STATICLIB}; scripts/build-shims.sh builds bx-bcpack first")
endif()
# The Rust std static runtime behind libbx_bcpack.a references Winsock and the
# NT native file APIs even when only the decoder is called; without these the
# mingw link fails on getsockopt/WSAGetLastError/NtReadFile and friends.
target_link_libraries(xcrdapi PRIVATE bx_runtime_veh "${BX_BCPACK_STATICLIB}" kernel32 uuid ws2_32 ntdll synchronization userenv)
target_compile_definitions(xcrdapi PRIVATE WIDL_EXPLICIT_AGGREGATE_RETURNS)
