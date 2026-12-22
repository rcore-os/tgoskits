cmake_minimum_required(VERSION 3.20)
project(dir-mutation-permissions C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(dir-mutation-permissions src/main.c)
target_include_directories(dir-mutation-permissions PRIVATE "${CMAKE_CURRENT_LIST_DIR}/../../../../../common/include")
target_compile_options(dir-mutation-permissions PRIVATE -Wall -Wextra -Werror)

install(TARGETS dir-mutation-permissions RUNTIME DESTINATION usr/bin/starry-test-suit)
