cmake_minimum_required(VERSION 3.20)
project(ramfs-stat-blocks C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(ramfs-stat-blocks src/main.c)
target_compile_options(ramfs-stat-blocks PRIVATE -Wall -Wextra -Werror)

install(TARGETS ramfs-stat-blocks RUNTIME DESTINATION usr/bin/starry-test-suit)
