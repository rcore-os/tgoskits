cmake_minimum_required(VERSION 3.20)

project(proc-sysctl-unsupported-limits C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(proc-sysctl-unsupported-limits src/main.c)
target_compile_options(proc-sysctl-unsupported-limits PRIVATE -Wall -Wextra -Werror)

install(TARGETS proc-sysctl-unsupported-limits RUNTIME DESTINATION usr/bin/starry-test-suit)
