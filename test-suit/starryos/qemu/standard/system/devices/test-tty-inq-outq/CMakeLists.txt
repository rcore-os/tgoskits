cmake_minimum_required(VERSION 3.20)
project(test-tty-inq-outq C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-tty-inq-outq src/main.c)
target_compile_options(test-tty-inq-outq PRIVATE -Wall -Wextra -Werror)
install(TARGETS test-tty-inq-outq RUNTIME DESTINATION usr/bin/starry-test-suit)
