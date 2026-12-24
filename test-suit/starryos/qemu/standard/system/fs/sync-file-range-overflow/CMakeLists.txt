cmake_minimum_required(VERSION 3.20)
project(sync-file-range-overflow C)

add_executable(sync-file-range-overflow src/main.c)
target_compile_options(sync-file-range-overflow PRIVATE -Wall -Wextra -Werror)

install(TARGETS sync-file-range-overflow RUNTIME DESTINATION usr/bin/starry-test-suit)
