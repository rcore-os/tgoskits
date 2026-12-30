cmake_minimum_required(VERSION 3.20)
project(syscall-test-clock-coarse C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(syscall-test-clock-coarse src/main.c)
target_compile_options(syscall-test-clock-coarse PRIVATE -Wall -Wextra -Werror)

install(TARGETS syscall-test-clock-coarse RUNTIME DESTINATION usr/bin/starry-test-suit)
