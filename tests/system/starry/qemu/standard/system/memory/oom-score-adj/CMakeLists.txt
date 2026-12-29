cmake_minimum_required(VERSION 3.20)
project(oom-score-adj C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(oom-score-adj src/main.c)
target_compile_options(oom-score-adj PRIVATE -Wall -Wextra -Werror)
install(TARGETS oom-score-adj RUNTIME DESTINATION usr/bin/starry-test-suit)
