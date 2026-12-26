cmake_minimum_required(VERSION 3.20)
project(bugfix-eventfd-short-copy C)

add_executable(bugfix-eventfd-short-copy src/main.c)
target_compile_options(bugfix-eventfd-short-copy PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-eventfd-short-copy RUNTIME DESTINATION usr/bin/starry-test-suit)
