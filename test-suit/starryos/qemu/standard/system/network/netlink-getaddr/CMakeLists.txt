cmake_minimum_required(VERSION 3.20)

project(netlink-getaddr C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(netlink-getaddr src/main.c)
target_compile_options(netlink-getaddr PRIVATE -Wall -Wextra -Werror)

install(TARGETS netlink-getaddr RUNTIME DESTINATION usr/bin/starry-test-suit)
