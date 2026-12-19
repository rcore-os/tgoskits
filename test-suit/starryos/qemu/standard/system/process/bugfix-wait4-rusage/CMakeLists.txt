cmake_minimum_required(VERSION 3.20)

project(bugfix-wait4-rusage C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-wait4-rusage src/main.c)
target_compile_options(bugfix-wait4-rusage PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-wait4-rusage RUNTIME DESTINATION usr/bin/starry-test-suit)
