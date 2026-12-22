cmake_minimum_required(VERSION 3.20)
project(test-proc-root-cwd C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(test-proc-root-cwd src/main.c)
target_include_directories(test-proc-root-cwd PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(test-proc-root-cwd PRIVATE -Wall -Wextra -Werror)

install(TARGETS test-proc-root-cwd RUNTIME DESTINATION usr/bin/starry-test-suit)
