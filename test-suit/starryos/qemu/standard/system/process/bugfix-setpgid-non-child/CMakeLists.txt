cmake_minimum_required(VERSION 3.20)
project(bugfix-setpgid-non-child C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(bugfix-setpgid-non-child src/main.c)
target_compile_options(bugfix-setpgid-non-child PRIVATE -Wall -Wextra -Werror)
install(TARGETS bugfix-setpgid-non-child RUNTIME DESTINATION usr/bin/starry-test-suit)