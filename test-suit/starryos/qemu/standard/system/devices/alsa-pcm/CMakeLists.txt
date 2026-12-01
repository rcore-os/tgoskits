cmake_minimum_required(VERSION 3.20)
project(starry_alsa_pcm C)
include(${CMAKE_CURRENT_LIST_DIR}/../../../../../common/cmake/starry_arch_filter.cmake)

# The x86_64 system profile supplies the VirtIO sound device.
starry_arch_filtered_executable(alsa-pcm "x86_64" "ALSA PCM requires the x86_64 system VirtIO sound profile" src/main.c)
target_compile_options(alsa-pcm PRIVATE -Wall -Wextra -Werror)
install(TARGETS alsa-pcm RUNTIME DESTINATION usr/bin/starry-test-suit)
