cmake_minimum_required(VERSION 3.20)
project(test-aarch64-signal-pstate C)
include(${CMAKE_CURRENT_LIST_DIR}/../../../../../common/cmake/starry_arch_filter.cmake)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

starry_arch_filtered_executable(
    test-aarch64-signal-pstate
    "aarch64"
    "test-aarch64-signal-pstate skipped on unsupported architecture"
    src/main.c
)
target_include_directories(test-aarch64-signal-pstate PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(test-aarch64-signal-pstate PRIVATE -Wall -Wextra -Werror)
install(TARGETS test-aarch64-signal-pstate RUNTIME DESTINATION usr/bin/starry-test-suit)
