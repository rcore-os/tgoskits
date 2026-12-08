cmake_minimum_required(VERSION 3.20)
project(test-dup-nofile C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(test-dup-nofile src/main.c)
target_include_directories(test-dup-nofile PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(test-dup-nofile PRIVATE -Wall -Wextra -Werror)
install(TARGETS test-dup-nofile RUNTIME DESTINATION usr/bin/starry-test-suit)
