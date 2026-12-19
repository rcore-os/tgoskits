cmake_minimum_required(VERSION 3.20)
project(bugfix-inotify-rename-attrib-truncate C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
add_executable(bugfix-inotify-rename-attrib-truncate src/main.c)
target_compile_options(bugfix-inotify-rename-attrib-truncate PRIVATE -Wall -Wextra -Werror)
target_link_options(bugfix-inotify-rename-attrib-truncate PRIVATE -static)
install(TARGETS bugfix-inotify-rename-attrib-truncate RUNTIME DESTINATION usr/bin/starry-test-suit)
