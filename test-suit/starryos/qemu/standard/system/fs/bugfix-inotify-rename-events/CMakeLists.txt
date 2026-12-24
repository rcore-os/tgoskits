cmake_minimum_required(VERSION 3.20)
project(bugfix-inotify-rename-events C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(bugfix-inotify-rename-events src/main.c)
target_compile_options(bugfix-inotify-rename-events PRIVATE -Wall -Wextra -Werror)
target_link_libraries(bugfix-inotify-rename-events PRIVATE pthread)
install(
    TARGETS bugfix-inotify-rename-events
    RUNTIME DESTINATION usr/bin/starry-test-suit
)
