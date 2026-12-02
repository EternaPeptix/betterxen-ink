bx_add_shim_dll(xaudio2_9 XAudio2_9 xaudio2_9.def
    xaudio2_9.cpp
)
set(BX_XMA_STATICLIB "${BX_ROOT_DIR}/target/x86_64-pc-windows-gnu/release/libbx_xma.a")
if(NOT EXISTS "${BX_XMA_STATICLIB}")
    message(FATAL_ERROR "Missing ${BX_XMA_STATICLIB}; scripts/build-shims.sh builds bx-xma first")
endif()
# Rust std's static runtime behind libbx_xma.a needs Winsock and the NT native
# file APIs even when only the XMA decoder is called; without these the mingw
# link fails on getsockopt/WSAGetLastError/NtReadFile and friends.
target_link_libraries(xaudio2_9 PRIVATE bx_runtime_veh "${BX_XMA_STATICLIB}" kernel32 ws2_32 ntdll synchronization userenv)
