cmake_minimum_required(VERSION 3.20)
project(test-fcntl-owner C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-fcntl-owner src/main.c)
target_include_directories(test-fcntl-owner PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(test-fcntl-owner PRIVATE -Wall -Wextra -Werror)
install(TARGETS test-fcntl-owner RUNTIME DESTINATION usr/bin/starry-test-suit)
