cmake_minimum_required(VERSION 3.20)

project(netlink-getlink C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(netlink-getlink src/main.c)
target_compile_options(netlink-getlink PRIVATE -Wall -Wextra -Werror)

install(TARGETS netlink-getlink RUNTIME DESTINATION usr/bin/starry-test-suit)
