cmake_minimum_required(VERSION 3.20)
project(fstatvfs-directory C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(fstatvfs-directory src/main.c)
target_include_directories(fstatvfs-directory PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(fstatvfs-directory PRIVATE -Wall -Wextra -Werror)
install(TARGETS fstatvfs-directory RUNTIME DESTINATION usr/bin/starry-test-suit)
