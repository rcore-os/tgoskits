cmake_minimum_required(VERSION 3.20)
project(test-unix-scm-credentials C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-unix-scm-credentials src/main.c)
target_compile_options(test-unix-scm-credentials PRIVATE -Wall -Wextra)

install(TARGETS test-unix-scm-credentials RUNTIME DESTINATION usr/bin/starry-test-suit)
