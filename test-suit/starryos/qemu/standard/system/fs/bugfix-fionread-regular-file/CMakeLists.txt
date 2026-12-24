cmake_minimum_required(VERSION 3.20)
project(bugfix-fionread-regular-file C)

add_executable(bugfix-fionread-regular-file src/main.c)
target_compile_options(bugfix-fionread-regular-file PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-fionread-regular-file RUNTIME DESTINATION usr/bin/starry-test-suit)
