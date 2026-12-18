cmake_minimum_required(VERSION 3.20)
project(epoll-nested-stale-ready C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(epoll-nested-stale-ready src/main.c)
target_include_directories(
    epoll-nested-stale-ready
    PRIVATE
    src
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include
)
target_compile_options(epoll-nested-stale-ready PRIVATE -Wall -Wextra -Werror)
install(TARGETS epoll-nested-stale-ready RUNTIME DESTINATION usr/bin/starry-test-suit)
