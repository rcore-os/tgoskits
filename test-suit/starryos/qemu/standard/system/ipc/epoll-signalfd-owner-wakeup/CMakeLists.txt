cmake_minimum_required(VERSION 3.20)
project(epoll-signalfd-owner-wakeup C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS OFF)

add_executable(epoll-signalfd-owner-wakeup src/main.c)
target_include_directories(
    epoll-signalfd-owner-wakeup
    PRIVATE
    src
    ${CMAKE_CURRENT_SOURCE_DIR}/../../../../../common/include
)
target_compile_options(epoll-signalfd-owner-wakeup PRIVATE -Wall -Wextra -Werror)
target_link_libraries(epoll-signalfd-owner-wakeup PRIVATE pthread)
install(TARGETS epoll-signalfd-owner-wakeup RUNTIME DESTINATION usr/bin/starry-test-suit)
