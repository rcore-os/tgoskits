cmake_minimum_required(VERSION 3.20)
project(sigkill-epoll-race C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(sigkill-epoll-race src/main.c)
target_include_directories(
    sigkill-epoll-race
    PRIVATE
    src
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include
)
target_compile_options(sigkill-epoll-race PRIVATE -Wall -Wextra -Werror)

install(TARGETS sigkill-epoll-race RUNTIME DESTINATION usr/bin/starry-test-suit)
