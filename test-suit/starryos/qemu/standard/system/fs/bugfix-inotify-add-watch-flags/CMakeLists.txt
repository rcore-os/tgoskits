cmake_minimum_required(VERSION 3.20)
project(bugfix-inotify-add-watch-flags C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(bugfix-inotify-add-watch-flags src/main.c)
target_compile_options(bugfix-inotify-add-watch-flags PRIVATE -Wall -Wextra -Werror)
install(
    TARGETS bugfix-inotify-add-watch-flags
    RUNTIME DESTINATION usr/bin/starry-test-suit
)
