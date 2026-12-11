cmake_minimum_required(VERSION 3.20)
project(syscall-test-file-transfer C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
add_executable(syscall-test-file-transfer src/main.c)
target_compile_options(syscall-test-file-transfer PRIVATE -Wall -Wextra -Werror)
install(TARGETS syscall-test-file-transfer RUNTIME DESTINATION usr/bin/starry-test-suit)
