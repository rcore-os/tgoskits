cmake_minimum_required(VERSION 3.20)

project(test-kexec-requires-initial-user-ns C)
include(${CMAKE_CURRENT_LIST_DIR}/../../../../../common/cmake/starry_arch_filter.cmake)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

starry_arch_filtered_executable(
    test-kexec-requires-initial-user-ns
    "(aarch64|riscv64)"
    "test-kexec-requires-initial-user-ns skipped on unsupported architecture"
    src/main.c
)
target_compile_options(test-kexec-requires-initial-user-ns PRIVATE -Wall -Wextra -Werror)

install(TARGETS test-kexec-requires-initial-user-ns RUNTIME DESTINATION usr/bin/starry-test-suit)
