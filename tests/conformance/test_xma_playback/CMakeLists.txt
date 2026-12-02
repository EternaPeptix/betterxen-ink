add_executable(test_xma_playback main.cpp)
target_compile_options(test_xma_playback PRIVATE -Wall -Wextra -Werror)
target_link_libraries(test_xma_playback PRIVATE kernel32)
add_dependencies(test_xma_playback xaudio2_9)
