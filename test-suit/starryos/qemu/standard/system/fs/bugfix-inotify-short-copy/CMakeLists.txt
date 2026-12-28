cmake_minimum_required(VERSION 3.20)
project(bugfix-inotify-short-copy C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-inotify-short-copy src/main.c)
target_compile_options(bugfix-inotify-short-copy PRIVATE -Wall -Wextra -Werror)
install(TARGETS bugfix-inotify-short-copy RUNTIME DESTINATION usr/bin/starry-test-suit)
