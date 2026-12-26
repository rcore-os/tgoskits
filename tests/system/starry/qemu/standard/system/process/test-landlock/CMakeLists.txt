cmake_minimum_required(VERSION 3.20)
project(test-landlock C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(test-landlock src/main.c)
target_compile_options(test-landlock PRIVATE -Wall -Wextra -Werror -pthread)
target_link_options(test-landlock PRIVATE -pthread)

install(TARGETS test-landlock RUNTIME DESTINATION usr/bin/starry-test-suit)
