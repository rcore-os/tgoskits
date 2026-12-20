cmake_minimum_required(VERSION 3.20)
project(bugfix-sigkill-epoll-race C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(bugfix-sigkill-epoll-race src/main.c)
target_include_directories(
    bugfix-sigkill-epoll-race
    PRIVATE
    src
    ${AXBUILD_HOST_ASSETS}/include
)
target_compile_options(bugfix-sigkill-epoll-race PRIVATE -Wall -Wextra -Werror)

install(TARGETS bugfix-sigkill-epoll-race RUNTIME DESTINATION usr/bin/starry-test-suit)
