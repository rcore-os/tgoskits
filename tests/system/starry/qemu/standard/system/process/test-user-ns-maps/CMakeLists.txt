cmake_minimum_required(VERSION 3.20)
project(test-user-ns-maps C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(test-user-ns-maps src/main.c)
target_compile_options(test-user-ns-maps PRIVATE -Wall -Wextra -Werror)

install(TARGETS test-user-ns-maps RUNTIME DESTINATION usr/bin/starry-test-suit)
