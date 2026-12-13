cmake_minimum_required(VERSION 3.20)
project(bugfix-sync-file-range-overflow C)

add_executable(bugfix-sync-file-range-overflow src/main.c)
target_compile_options(bugfix-sync-file-range-overflow PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-sync-file-range-overflow RUNTIME DESTINATION usr/bin/starry-test-suit)
