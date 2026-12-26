cmake_minimum_required(VERSION 3.20)
project(bugfix-pipe-short-copy C)

add_executable(bugfix-pipe-short-copy src/main.c)
target_compile_options(bugfix-pipe-short-copy PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-pipe-short-copy RUNTIME DESTINATION usr/bin/starry-test-suit)
