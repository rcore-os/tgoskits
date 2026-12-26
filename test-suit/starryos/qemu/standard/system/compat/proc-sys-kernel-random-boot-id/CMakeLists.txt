cmake_minimum_required(VERSION 3.20)

project(proc-sys-kernel-random-boot-id C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(proc-sys-kernel-random-boot-id src/main.c)
target_compile_options(
    proc-sys-kernel-random-boot-id
    PRIVATE -Wall -Wextra -Werror
)
target_link_options(proc-sys-kernel-random-boot-id PRIVATE -static)

install(
    TARGETS proc-sys-kernel-random-boot-id
    RUNTIME DESTINATION usr/bin/starry-test-suit
)
