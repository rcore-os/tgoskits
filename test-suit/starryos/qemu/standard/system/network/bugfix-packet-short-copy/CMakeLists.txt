cmake_minimum_required(VERSION 3.20)
project(bugfix-packet-short-copy C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-packet-short-copy src/main.c)
target_compile_options(bugfix-packet-short-copy PRIVATE -Wall -Wextra -Werror)
install(TARGETS bugfix-packet-short-copy RUNTIME DESTINATION usr/bin/starry-test-suit)
