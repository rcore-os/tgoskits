cmake_minimum_required(VERSION 3.20)
project(bugfix-open-fifo-trunc C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-open-fifo-trunc src/main.c)
target_compile_options(bugfix-open-fifo-trunc PRIVATE -Wall -Wextra -Werror)
install(TARGETS bugfix-open-fifo-trunc RUNTIME DESTINATION usr/bin/starry-test-suit)
