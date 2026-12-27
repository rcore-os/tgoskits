cmake_minimum_required(VERSION 3.20)
project(syscall-test-clock-nanosleep C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(syscall-test-clock-nanosleep src/main.c)
target_include_directories(syscall-test-clock-nanosleep PRIVATE "${AXBUILD_HOST_ASSETS}/include")
target_compile_options(syscall-test-clock-nanosleep PRIVATE -Wall -Wextra -Werror)

install(TARGETS syscall-test-clock-nanosleep RUNTIME DESTINATION usr/bin/starry-test-suit)
