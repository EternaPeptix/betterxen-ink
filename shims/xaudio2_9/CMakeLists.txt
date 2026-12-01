bx_add_shim_dll(xaudio2_9 XAudio2_9 xaudio2_9.def
    xaudio2_9.cpp
)
target_link_libraries(xaudio2_9 PRIVATE bx_runtime_veh kernel32)
