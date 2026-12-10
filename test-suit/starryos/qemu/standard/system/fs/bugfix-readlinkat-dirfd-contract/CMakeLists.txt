cmake_minimum_required(VERSION 3.20)

project(bugfix-readlinkat-dirfd-contract C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-readlinkat-dirfd-contract src/main.c)
target_compile_options(bugfix-readlinkat-dirfd-contract PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-readlinkat-dirfd-contract RUNTIME DESTINATION usr/bin/starry-test-suit)
