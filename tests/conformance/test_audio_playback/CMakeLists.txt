add_executable(test_audio_playback main.cpp)
target_compile_options(test_audio_playback PRIVATE -Wall -Wextra -Werror)
target_link_libraries(test_audio_playback PRIVATE kernel32 psapi)
add_dependencies(test_audio_playback xaudio2_9)
