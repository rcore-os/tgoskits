cmake_minimum_required(VERSION 3.20)
project(syscall-test-fadvise-path-fd C)

add_executable(syscall-test-fadvise-path-fd src/main.c)
target_compile_options(syscall-test-fadvise-path-fd PRIVATE -Wall -Wextra -Werror)
install(TARGETS syscall-test-fadvise-path-fd RUNTIME DESTINATION usr/bin/starry-test-suit)
