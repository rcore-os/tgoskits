cmake_minimum_required(VERSION 3.20)
project(bugfix-timerfd-short-copy C)

add_executable(bugfix-timerfd-short-copy src/main.c)
target_compile_options(bugfix-timerfd-short-copy PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-timerfd-short-copy RUNTIME DESTINATION usr/bin/starry-test-suit)
