cmake_minimum_required(VERSION 3.20)

project(socket-qos-options C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(socket-qos-options src/main.c)
target_include_directories(socket-qos-options PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include)
target_compile_options(socket-qos-options PRIVATE -Wall -Wextra -Werror)

install(TARGETS socket-qos-options RUNTIME DESTINATION usr/bin/starry-test-suit)
