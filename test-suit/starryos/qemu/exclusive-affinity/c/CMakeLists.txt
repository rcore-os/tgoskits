cmake_minimum_required(VERSION 3.20)
project(exclusive-affinity C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(exclusive-affinity src/main.c)
target_compile_options(exclusive-affinity PRIVATE -Wall -Wextra -Werror)

install(TARGETS exclusive-affinity RUNTIME DESTINATION usr/bin)
