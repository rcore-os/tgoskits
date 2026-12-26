cmake_minimum_required(VERSION 3.10)
project(test-squashfs-loop C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_FLAGS "${CMAKE_C_FLAGS} -Os -static -Wall -Wextra")

add_executable(test-squashfs-loop src/main.c)
install(TARGETS test-squashfs-loop RUNTIME DESTINATION usr/bin/starry-test-suit)
